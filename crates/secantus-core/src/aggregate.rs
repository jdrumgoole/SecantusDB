//! Aggregation pipeline — Rust port of `secantus.aggregate.apply_pipeline`
//! (Phase 2). Operates on an in-memory list of documents behind a list-of-docs
//! byte seam, reusing the already-ported leaf engines (`query::matches`,
//! `expressions::evaluate`, the `paths` helpers) so a pure pipeline runs end to
//! end in Rust without re-entering Python per stage / per doc.
//!
//! Graceful whole-pipeline fallback: if any stage isn't ported (the storage-
//! backed `$lookup`/`$graphLookup`/`$geoNear`/`$out`/`$merge`, non-deterministic
//! `$sample`, or date-unit `$densify`) or any inner expression defers, the
//! entire `apply_pipeline` returns `Fallback` and the pure-Python pipeline runs
//! instead. Every pipeline stage that doesn't touch `Storage` is now ported.
//!
//! Handled stages: `$match`, `$limit`, `$skip`, `$count`, `$project`,
//! `$addFields`/`$set`, `$unset`, `$replaceRoot`/`$replaceWith`, `$sort`
//! (cross-type BSON ordering via `order::cmp`, deferring Decimal128 / exotic
//! sort keys), `$unwind`, `$group`/`$sortByCount`/`$bucket` (see `group.rs` —
//! defers on the cross-type key / accumulator cases Python can't reproduce
//! without raising), `$facet` (recursive sub-pipelines), and `$densify` (numeric
//! path; date-unit densify defers — see `densify.rs`).

use crate::vars::Vars;
use bson::{Bson, Document};

use std::cmp::Ordering;

use crate::collation::Collation;
use crate::numeric::{as_int_like, int_to_bson};
use crate::{
    deadline, densify, docstore, expressions, fill, group, memlimit, order, paths, query,
    windowfields,
};

pub use crate::fallback::Fallback;

type R<T> = Result<T, Fallback>;

fn evaluate(expr: &Bson, doc: &Document, vars: &Vars) -> R<Bson> {
    expressions::evaluate(doc, expr, vars)
}

pub fn apply_pipeline(
    mut docs: Vec<Document>,
    pipeline: &[Bson],
    vars: &Vars,
    coll: Option<&Collation>,
) -> R<Vec<Document>> {
    // Every comparison a stage makes -- an expression's `$eq`, a `$group`
    // key, `$sortArray` -- reads the active collation. A pipeline with none
    // leaves whatever its caller set.
    let _active = coll.map(|c| crate::collation::activate(Some(c)));
    // The stages a caller ran before this slice (`behind_stages`), taken so
    // a pipeline nested inside this one (a `$lookup`'s) starts afresh.
    let behind = BEHIND.with(std::cell::Cell::take);
    let _behind = BehindStages(behind);
    // The stages ahead of the `$facet` this pipeline is a facet of, taken
    // so a pipeline nested inside it starts afresh (RM-1080).
    let ahead = FACET_AHEAD.with(|a| std::mem::take(&mut *a.borrow_mut()));
    // A leading `$sort` the caller's query layer runs (RM-315).
    let leading = LEADING_SORT.with(|l| l.take());
    // What the caller asked to be told its stages pass on (RM-360).
    let mut keeper = crate::passed::Keeper::start();
    // What mongod's scan keeps of each document: the fields the whole
    // pipeline reads.
    let scanned = {
        let mut all: Vec<Bson> = pipeline.to_vec();
        DOWNSTREAM.with(|d| all.extend(d.borrow().iter().cloned()));
        group::downstream_fields(&all)
    };
    // The query layer's `$sort`: what it counted, and the stage its
    // executor's documents reach through the cursor stage (RM-326), which
    // reports it once per load, spilled or not (RM-400). Its sizes are those
    // of the documents that reach that stage.
    let mut cursor_read: Option<memlimit::CursorRead> = None;
    let note_read = |read: &mut Option<memlimit::CursorRead>, i: usize, docs: &[Document]| {
        if let Some(mut read) = read.take_if(|read| read.at == i) {
            read.sizes = docs.iter().map(memlimit::bson_len).collect();
            memlimit::note_cursor_read(read);
        }
    };
    // Each document's storage as mongod would have it, once a stage has
    // changed it in a way a later sort or window counts (RM-408). `None`:
    // every document is as it was read.
    // The storages a run ahead of this one left its documents in, when the
    // caller carried them across a stage it runs itself (a `$unionWith`).
    let mut stores: Option<Vec<docstore::Stored>> = CARRIED_STORES
        .with(|c| c.borrow_mut().take())
        .filter(|st| st.len() == docs.len());
    // A facet takes the documents the stages ahead of the `$facet` handed
    // it, stored as they left them: a classic `$group`'s built field by field, which
    // a sort in the facet counts as it would with no `$facet` (measured
    // 8.2.11: 20,650 bytes for the top 50 of 300 groups either way,
    // RM-1080).
    // An SBE `$group`'s a sort right behind it sizes itself
    // (`after_sbe_group`).
    let sbe_group_ahead = matches!(facet_group(&ahead), Some((_, true)));
    if counts_storage(pipeline) {
        if let Some((spec, false)) = facet_group(&ahead) {
            stores = Some(group::output_stores(spec, &docs));
        }
    }
    // What a `$vectorSearch` found, each read whole and carrying the search's
    // metadata, its sort key the score (measured 8.2.11, 2026-12-29: 271
    // bytes a document over its own).
    if stores.is_none()
        && !docs.is_empty()
        && docs.iter().all(|d| d.contains_key(SEARCH_SCORE))
        && (counts_storage(pipeline)
            || keeps_stores()
            || pipeline.iter().any(|st| stage_name_of(st) == "$group"))
    {
        stores = Some(
            docs.iter()
                .map(|d| {
                    let mut s = docstore::Stored::read_whole(d);
                    s.set_sort_key(d.get(SEARCH_SCORE).cloned().into_iter().collect());
                    s
                })
                .collect(),
        );
    }
    let read_stores = |docs: &[Document]| -> Vec<docstore::Stored> {
        docs.iter()
            .map(|d| {
                docstore::Stored::read(match &scanned {
                    Some(f) => memlimit::fields_size(d, f) - memlimit::DOCUMENT_OVERHEAD,
                    None => memlimit::bson_len(d),
                })
            })
            .collect()
    };
    let mut i = 0;
    // The stage that ran in SBE before this iteration.
    let mut ran_in_sbe: Option<&str> = None;
    while i < pipeline.len() {
        if let Some(name) = ran_in_sbe.take() {
            crate::sbe::note_ran(name, docs.len());
        }
        note_read(&mut cursor_read, i, &docs);
        keeper.reach(i, docs.len());
        let Bson::Document(s) = &pipeline[i] else {
            return Err(Fallback::Defer);
        };
        if s.len() != 1 {
            return Err(Fallback::Defer); // Python raises; defer so it raises there
        }
        let (name, spec) = s.iter().next().unwrap();
        if crate::sbe::active() && name != crate::sbe::ENGINE_STAGE {
            ran_in_sbe = Some(name.as_str());
        }
        // A later stage that reads the sort key keeps mongod 8.2.11 from
        // pruning the documents a `$replaceRoot` / `$replaceWith` reads, so
        // its 40228 names the WHOLE input document (RM-623).
        let replaces_root = |name: &str, spec: &Bson| match name {
            "$replaceRoot" | "$replaceWith" => true,
            "$_secantusCarry" => spec
                .as_document()
                .and_then(|c| c.get_document("stage").ok())
                .and_then(|inner| inner.keys().next())
                .is_some_and(|n| n == "$replaceRoot" || n == "$replaceWith"),
            _ => false,
        };
        let _whole = (replaces_root(name, spec) && pipeline[i + 1..].iter().any(reads_sort_key))
            .then(WholeInput::set);
        // `maxTimeMS` bounds the whole pipeline: between stages is the one
        // point every stage passes through, including those (a `$sort`) that
        // are a single call with no per-document loop to poll from.
        deadline::check_now()?;
        if name == "$unwind"
            && !pipeline[..i]
                .iter()
                .any(|st| stage_name_of(st) == "$unwind")
        {
            // A window `$sort` mongod hoists ahead of this `$unwind` sorts
            // the documents it takes, each then unwound in place (RM-640).
            if let Some(order) = hoisted_window_order(&docs, pipeline, i, vars)? {
                let mut taken: Vec<Option<Document>> = docs.into_iter().map(Some).collect();
                docs = order
                    .iter()
                    .map(|&j| taken[j].take().expect("each place once"))
                    .collect();
                if let Some(st) = stores.take() {
                    stores = Some(order.iter().map(|&j| st[j].clone()).collect());
                }
            }
        }
        if name == "$setWindowFields" {
            // mongod runs the stage behind a `$sort` on its partition and
            // `sortBy`, which its budget holds like any other (RM-315).
            let before = &pipeline[..i];
            let computed = computed_partition(spec);
            let source = window_sort_source(before, leading, computed);
            let mut sizes = window_storage(
                spec,
                &docs,
                before,
                source,
                computed,
                true,
                vars,
                stores.take(),
                &read_stores,
            );
            // A sort mongod hoists ahead of an `$unwind` orders the
            // documents the `$unwind` took, which are not the ones here:
            // those were sorted there (`hoisted_window_order`) and keep
            // the order they came in (RM-640).
            let hoisted_past_unwind = !computed
                && before.iter().any(|st| stage_name_of(st) == "$unwind")
                && spec.as_document().is_some_and(|s| {
                    hoists_to_front(
                        before,
                        s.get("partitionBy")
                            .filter(|by| !is_constant_expression(by, &[])),
                        s.get_document("sortBy").ok(),
                    )
                });
            if let Some(source) = source {
                let fields = match source {
                    crate::sorter::SortSource::QueryLayer => None,
                    _ => scanned.as_ref(),
                };
                let before = memlimit::report();
                let order = window_sort_budget(
                    &docs,
                    spec,
                    vars,
                    source,
                    fields,
                    sizes.as_ref().map(|(sort, _)| sort.as_slice()),
                )?;
                let sort = memlimit::report().less(&before);
                // The stage takes its documents in the order that sort left
                // them, so documents whose keys tie come as mongod's
                // `std::sort` (or its spilled runs' merge) puts them, not as
                // they were read (RM-527). The stage's own ordering is
                // stable, so it keeps them there.
                // Documents the read sorted already keep that order.
                let read_sorted = source == crate::sorter::SortSource::QueryLayer
                    && LEADING_INPUT.with(|l| l.borrow_mut().take()).is_some();
                if let Some(order) = order.filter(|_| !hoisted_past_unwind && !read_sorted) {
                    let mut taken: Vec<Option<Document>> = docs.into_iter().map(Some).collect();
                    docs = order
                        .iter()
                        .map(|&i| taken[i].take().expect("each place once"))
                        .collect();
                    if let Some((_, cache)) = sizes.as_mut() {
                        *cache = order.iter().map(|&i| cache[i]).collect();
                    }
                }
                if source == crate::sorter::SortSource::QueryLayer {
                    // The executor hands the stage its documents sorted.
                    let sizes = docs.iter().map(memlimit::bson_len).collect();
                    memlimit::note_cursor_read(memlimit::CursorRead {
                        sort,
                        sizes,
                        at: i,
                        limited: false,
                        reads: Default::default(),
                    });
                }
            }
            let cache = sizes.as_ref().map(|(_, cache)| cache.as_slice());
            let (out, next, _) = window_fields_streamed(
                spec,
                docs,
                pipeline,
                i,
                vars,
                coll,
                false,
                cache.map(|c| (c, None)),
                None,
            )?;
            docs = out;
            i += 1 + next;
            continue;
        }
        if name == "$_internalSetWindowFields" {
            // What `$setWindowFields` runs behind its `$sort`: no sort of
            // its own (RM-328).
            // A document carrying the sort key a `$sort` handed on as a
            // field (RM-410) is sized by that key, as the stage counts it.
            // Behind a `$sort` of the pipeline's, which set each storage's
            // key, the storages stand (RM-893: a leading `$sort`'s key
            // carried through a wrap is replaced by the window's own).
            let resorted = i > 0
                && stage_name_of(&pipeline[i - 1]) == "$sort"
                && stores
                    .as_ref()
                    .is_some_and(|st| st.iter().all(|s| s.metadata() != 0));
            let keyed = !resorted
                && docs
                    .iter()
                    .any(|d| d.contains_key(windowfields::SORT_KEY_FIELD));
            let held = stores.take();
            // The documents come out in the order they went in, each with
            // the rank set, unless a stage fused behind it drops some.
            let kept = held.clone();
            let cache: Option<Vec<usize>> = match held {
                Some(st) if !keyed => Some(st.iter().map(docstore::Stored::approximate).collect()),
                // A document carrying the key as a hidden field holds it as
                // metadata beside whatever storage the stages ahead gave it
                // (a wrapped root's own, RM-1100).
                Some(st) if st.len() == docs.len() => Some(
                    st.iter()
                        .zip(&docs)
                        .map(|(s, d)| {
                            // A one-field sort's key is its value, not an array.
                            let key = d.get(windowfields::SORT_KEY_FIELD).map(|k| match k {
                                Bson::Array(a) if a.len() == 1 => a[0].clone(),
                                k => k.clone(),
                            });
                            s.approximate() - s.metadata()
                                + key.map_or(0, |k| {
                                    memlimit::SORT_KEY_METADATA + memlimit::classic_size(&k)
                                })
                        })
                        .collect(),
                ),
                _ => None,
            };
            // Behind a `$sort` that set the keys, the rank holds the key it
            // set, which the documents do not carry as a field.
            let kept_keys: Option<Vec<Option<Bson>>> = match (resorted, cache.is_some()) {
                // The key a window's `$sort` attached, carried through the
                // stages behind it (a `$replaceRoot` copies the metadata).
                (false, true)
                    if !keyed
                        && kept.as_ref().is_some_and(|st| {
                            st.len() == docs.len() && st.iter().all(|s| s.sort_key().is_some())
                        }) =>
                {
                    kept.as_ref()
                        .map(|st| st.iter().map(|s| s.sort_key().cloned()).collect())
                }
                (true, true) => pipeline[i - 1]
                    .as_document()
                    .and_then(|d| d.get("$sort"))
                    .map(|by| {
                        docs.iter()
                            .map(|d| crate::sorter::sort_key(d, by).map(|k| Some(Bson::Array(k))))
                            .collect::<R<Vec<_>>>()
                    })
                    .transpose()?,
                _ => None,
            };
            let (out, next, kept) = window_fields_streamed(
                spec,
                docs,
                pipeline,
                i,
                vars,
                coll,
                true,
                cache.as_deref().map(|c| (c, kept_keys.as_deref())),
                kept,
            )?;
            stores = kept;
            docs = out;
            i += 1 + next;
            continue;
        }
        if name == "$sort" {
            let before = &pipeline[..i];
            let plan = DOWNSTREAM.with(|d| {
                SortPlan::of(
                    spec,
                    before,
                    &pipeline[i + 1..],
                    &d.borrow(),
                    leading,
                    crate::sbe::active(),
                )
            });
            let (source, limit) = (plan.source, plan.limit);
            if plan.keys_documents() {
                let st = stores.get_or_insert_with(|| read_stores(&docs));
                for (s, d) in st.iter_mut().zip(&docs) {
                    s.set_sort_key(crate::sorter::sort_key(d, spec)?);
                }
            }
            let sizes = match stores.as_ref().filter(|_| plan.of_pipeline()) {
                Some(st) => Some(st.iter().map(docstore::Stored::for_sorter).collect()),
                // A key that is a sub-document is the group's built one,
                // not a document read from BSON as the sorter sizes it.
                None if source == Some(crate::sorter::SortSource::Stored)
                    && (after_sbe_group(before) || (before.is_empty() && sbe_group_ahead)) =>
                {
                    let group = if before.is_empty() {
                        facet_group(&ahead).map(|(g, _)| g)
                    } else {
                        sbe_group_of(before)
                    };
                    Some(sbe_group_sizes(&docs, spec, group)?)
                }
                None => None,
            };
            // Where each document goes, to keep its storage beside it: the
            // sorter's own order where it sorts them, since its ties come
            // in the C++ library's order (`sorter::sort_held`).
            let stable = |docs: &[Document]| -> R<Option<Vec<usize>>> {
                match &stores {
                    Some(_) => stable_order(docs, spec).map(Some),
                    None => Ok(None),
                }
            };
            let order;
            let before = memlimit::report();
            // Of the query's plan, or a stage of the pipeline's own.
            let refused = |f| match plan.first && leading.is_some() {
                true => crate::sorter::plan_refused(f),
                false => f,
            };
            // The query layer's sort: counted over what its plan gave it, in
            // that order -- which documents a top-k sorter keeps (RM-399),
            // which a spilled run holds (RM-395), and every key a sorter of
            // one saw (RM-468) -- while the documents it hands on are the
            // read's, already sorted and limited.
            let input =
                match source {
                    Some(
                        crate::sorter::SortSource::QueryLayer | crate::sorter::SortSource::Sbe,
                    ) if plan.first => LEADING_INPUT.with(|l| l.borrow_mut().take()),
                    _ => None,
                };
            docs = match (source, input) {
                (None, _) => {
                    order = stable(&docs)?;
                    sort_stage(docs, spec)?
                }
                (Some(source), Some(input)) => {
                    order = stable(&docs)?;
                    let (merged, _) = budgeted_sort_stage(
                        input,
                        spec,
                        source,
                        plan.fields.as_ref(),
                        (None, plan.made.as_ref()),
                        None,
                        limit,
                        plan.beside.as_ref(),
                    )
                    .map_err(refused)?;
                    // Merged from runs, documents that compare equal come in
                    // the runs' order, not in the one the read left them.
                    let spilled = memlimit::report().less(&before).sort_spills > 0;
                    let hidden = |d: &Document| d.keys().any(|k| docstore::is_metadata(k));
                    if spilled && stores.is_none() && !docs.first().is_some_and(hidden) {
                        docs = merged;
                    }
                    docs.truncate(limit.unwrap_or(usize::MAX));
                    docs
                }
                (Some(source), None) => {
                    let (sorted, placed) = budgeted_sort_stage(
                        docs,
                        spec,
                        source,
                        plan.fields.as_ref(),
                        (plan.added.as_ref(), plan.made.as_ref()),
                        sizes.as_deref(),
                        limit,
                        plan.beside.as_ref(),
                    )
                    .map_err(refused)?;
                    order = stores.is_some().then_some(placed);
                    sorted
                }
            };
            if let (Some(st), Some(order)) = (stores.take(), order) {
                stores = Some(
                    order
                        .into_iter()
                        .take(docs.len())
                        .map(|k| st[k].clone())
                        .collect(),
                );
            }
            let sort = memlimit::report().less(&before);
            if source == Some(crate::sorter::SortSource::QueryLayer) {
                // The stages after it the query layer also takes.
                let mut at = i + 1;
                while pipeline.get(at).is_some_and(|st| {
                    matches!(
                        stage_name_of(st),
                        "$match" | "$skip" | "$limit" | "$project" | "$unset"
                    )
                }) {
                    at += 1;
                }
                let limited = pipeline[i + 1..at]
                    .iter()
                    .any(|st| stage_name_of(st) == "$limit");
                cursor_read = Some(memlimit::CursorRead {
                    sort,
                    sizes: Vec::new(),
                    at,
                    limited,
                    reads: Default::default(),
                });
            }
            i += 1;
            continue;
        }
        // A new root built around `$$ROOT` that the command layer wraps to
        // carry the sort key past it is the same wrap: the key is metadata
        // to mongod, no field of either document (RM-893).
        if let Some((inner_name, inner_spec, fields)) = carried_root(name, spec) {
            if counts_storage(&pipeline[i + 1..]) || keeps_stores() {
                let strip = |d: &Document| {
                    let mut d = d.clone();
                    for f in &fields {
                        d.remove(f);
                    }
                    d
                };
                let inputs: Vec<Document> = docs.iter().map(strip).collect();
                let mut st = stores.take().unwrap_or_else(|| read_stores(&inputs));
                scanned_sort_keys(&pipeline[..i], &pipeline[i + 1..], &inputs, &mut st)?;
                let out = apply_stage(name, spec, docs, vars, coll)?;
                if out.len() == inputs.len() {
                    stores = Some(
                        inputs
                            .iter()
                            .zip(st)
                            .zip(&out)
                            .map(|((d, s), o)| {
                                replaced_storage(&inner_name, &inner_spec, d, s, &strip(o))
                            })
                            .collect(),
                    );
                }
                if keeper.wants(i) {
                    keeper.note(i, &vec![1; out.len()]);
                }
                docs = out;
                i += 1;
                continue;
            }
        }
        // The stages whose effect on a document's storage is modelled: a
        // storage is kept through them once one changes it and a sort or a
        // window lies ahead to count it.
        // (`$unset` starts none: at the front mongod's scan takes it, as a
        // projection that reads each document into new BSON. Nor does an
        // inclusion `$project`, RM-519.)
        let modelled = is_modelled(name, spec);
        // A new root an expression object builds is a storage of its own,
        // holding what it points at -- the input's own, for `$$ROOT`
        // (RM-893).
        let builds_root = builds_new_root(name, spec);
        // A projection with a computed field builds each document
        // (`MutableDocument`); one with none copies its BSON (RM-519).
        let computes = name == "$project"
            && spec
                .as_document()
                .and_then(docstore::Inclusion::parse)
                .is_some_and(|inc| inc.computed());
        let changes = builds_root
            || computes
            // A `$match` the query took is none of the pipeline's: only
            // one with no sort behind it in the query is (`leading`).
            || (name == "$match" && leading.is_none())
            || matches!(
                name.as_str(),
                "$unwind" | "$addFields" | "$set" | "$redact" | "$_secantusSetMetadata"
            );
        let fresh =
            stores.is_none() && changes && (counts_storage(&pipeline[i + 1..]) || keeps_stores());
        if fresh {
            stores = Some(read_stores(&docs));
        }
        // The groups an SBE `$group` hands back are built field by field
        // (`docstore::sbe_built`): a modelled stage behind it changes that
        // storage, not BSON read (RM-638). A `$sort` right behind it sizes
        // them itself (`after_sbe_group`).
        if stores.is_none()
            && name == crate::sbe::ENGINE_STAGE
            && after_sbe_group(&pipeline[..=i])
            && pipeline
                .get(i + 1)
                .is_some_and(|st| !counts_storage(std::slice::from_ref(st)))
            && counts_storage(&pipeline[i + 1..])
        {
            let backed = sbe_group_of(&pipeline[..=i])
                .map(record_backed)
                .unwrap_or_default();
            stores = Some(
                docs.iter()
                    .map(|d| docstore::sbe_built_over(d, &backed))
                    .collect(),
            );
        }
        // A `$group` takes the storage its input kept, to size what a
        // `$first` holds of it (RM-1100).
        let _group_input = (name == "$group")
            .then(|| stores.take().filter(|st| st.len() == docs.len()))
            .flatten()
            .map(group::InputStores::set);
        if !modelled {
            stores = None;
        }
        if builds_root || holds_root(name, spec) || fresh {
            if let Some(st) = stores.as_mut() {
                scanned_sort_keys(&pipeline[..i], &pipeline[i + 1..], &docs, st)?;
            }
        }
        if let Some(st) = stores.take() {
            let tracks = memlimit::tracks_reads(i)
                && matches!(name.as_str(), "$match" | "$unwind" | "$redact");
            let (out, kept, each) = stored_stage(name, spec, docs, st, vars, coll)?;
            if tracks {
                memlimit::note_stage_reads(i, reads_of(&each));
            }
            if keeper.wants(i) {
                keeper.note(i, &each);
            }
            docs = out;
            stores = Some(kept);
            i += 1;
            continue;
        }
        let _shape = InputShape::set(shape_behind(behind, input_shape_at(&pipeline[..i])));
        // A `$facet`'s sub-pipelines run behind the stages ahead of it
        // (RM-1080).
        let _facet = (name == "$facet").then(|| FacetAhead::set(&pipeline[..i]));
        docs = if matches!(name.as_str(), "$match" | "$unwind" | "$redact")
            && (memlimit::tracks_reads(i) || keeper.wants(i))
        {
            // mongod pulls a document at a time through these: keep which
            // input each output came from (RM-326, RM-360).
            let mut out = Vec::with_capacity(docs.len());
            let mut each = Vec::with_capacity(docs.len());
            for d in docs {
                let one = apply_stage(name, spec, vec![d], vars, coll)?;
                each.push(one.len());
                out.extend(one);
            }
            if memlimit::tracks_reads(i) {
                memlimit::note_stage_reads(i, reads_of(&each));
            }
            if keeper.wants(i) {
                keeper.note(i, &each);
            }
            out
        } else {
            apply_stage(name, spec, docs, vars, coll)?
        };
        // mongod runs these two as a `$group` and a `$sort` of its groups.
        let sorts_groups = match name.as_str() {
            "$sortByCount" => Some(bson::bson!({"count": -1})),
            "$bucket" => Some(bson::bson!({"_id": 1})),
            _ => None,
        };
        if let Some(sort) = sorts_groups {
            let sizes = sbe_group_sizes(&docs, &sort, None)?;
            (docs, _) = budgeted_sort_stage(
                docs,
                &sort,
                crate::sorter::SortSource::Stored,
                None,
                (None, None),
                Some(&sizes),
                limit_for_pushdown(&pipeline[i + 1..]),
                None,
            )?;
        }
        // A `$group` builds the documents it returns (RM-408).
        if name == "$group"
            && !crate::sbe::active()
            && (counts_storage(&pipeline[i + 1..]) || keeps_stores())
        {
            stores = Some(group::output_stores(spec, &docs));
        }
        i += 1;
    }
    if let Some(name) = ran_in_sbe.take() {
        crate::sbe::note_ran(name, docs.len());
    }
    note_read(&mut cursor_read, pipeline.len(), &docs);
    keeper.reach(pipeline.len(), docs.len());
    keeper.finish();
    deadline::check_now()?;
    if KEEP_LEFT.with(std::cell::Cell::get) {
        LEFT_STORES.with(|l| *l.borrow_mut() = stores.take().filter(|st| st.len() == docs.len()));
    }
    Ok(docs)
}

thread_local! {
    /// Whether `apply_pipeline` keeps the storages it ends with.
    static KEEP_LEFT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// The storage of each document the pipeline `apply_pipeline` ran last
    /// left, when its stages kept them.
    static LEFT_STORES: std::cell::RefCell<Option<Vec<docstore::Stored>>> =
        const { std::cell::RefCell::new(None) };
    /// What the next `apply_pipeline` takes as the storage of its documents.
    static CARRIED_STORES: std::cell::RefCell<Option<Vec<docstore::Stored>>> =
        const { std::cell::RefCell::new(None) };
}

/// While the guard lives, `apply_pipeline` keeps the storage its documents
/// end with for [`take_left_stores`] (they are dropped otherwise).
pub struct KeepLeft(bool);

impl Drop for KeepLeft {
    fn drop(&mut self) {
        KEEP_LEFT.with(|k| k.set(self.0));
        if !self.0 {
            LEFT_STORES.with(|l| l.borrow_mut().take());
        }
    }
}

pub fn keep_left_stores() -> KeepLeft {
    KeepLeft(KEEP_LEFT.with(|k| k.replace(true)))
}

/// The storage of the documents the last `apply_pipeline` on this thread
/// left, for a caller that runs a stage between two of its runs and hands
/// the documents on ([`carry_stores`]); `None` when its stages kept none.
pub fn take_left_stores() -> Option<Vec<docstore::Stored>> {
    LEFT_STORES.with(|l| l.borrow_mut().take())
}

/// Sets what [`take_left_stores`] gives, for a stage between two runs that
/// knows the storage of the documents it made.
pub fn set_left_stores(stores: Option<Vec<docstore::Stored>>) {
    LEFT_STORES.with(|l| *l.borrow_mut() = stores);
}

/// Hands the storages to the next `apply_pipeline` on this thread, for the
/// documents it is given (a `$unionWith`'s output is the documents ahead of
/// it and those its pipeline made, each with the storage it had: mongod
/// passes the documents on as they are).
pub fn carry_stores(stores: Option<Vec<docstore::Stored>>) {
    CARRIED_STORES.with(|c| *c.borrow_mut() = stores);
}

/// mongod's message (5984700) for a path of as many components as a
/// `FieldPath` may have, where a stage writes or walks a document by it.
pub const PATH_LIMIT: &str = "Field path exceeds path length limit";

/// Whether `path` is as long as a `FieldPath` may be, which mongod parses and
/// then cannot follow.
pub fn at_path_limit(path: &str) -> bool {
    crate::expr_parse::longer_than(path, crate::depth::MAX_BSON - 1)
}

fn partition_at_path_limit(spec: &Bson) -> bool {
    spec.as_document()
        .and_then(|s| s.get_array("partitionByFields").ok())
        .is_some_and(|by| by.iter().filter_map(Bson::as_str).any(at_path_limit))
}

/// What mongod refuses about the paths of a stage as it handles its first
/// document (measured 8.2.11, 2026-12-28).
pub fn run_path_refusal(name: &str, spec: &Bson) -> Option<Fallback> {
    let named = |field: &str| spec.as_document()?.get_str(field).ok();
    let at_limit = |field: &str| named(field).is_some_and(at_path_limit);
    let refused = match name {
        "$unwind" => {
            spec.as_str().is_some_and(at_path_limit)
                || at_limit("path")
                || at_limit("includeArrayIndex")
        }
        "$densify" => at_limit("field") || partition_at_path_limit(spec),
        "$graphLookup" => {
            // Each step of the walk is a filter on the field.
            if named("connectToField").is_some_and(query::is_too_long_a_path) {
                return Some(
                    Fallback::mongo(5_729_100, crate::expr_parse::FIELD_PATH_TOO_LONG)
                        .with_folded(false),
                );
            }
            at_limit("as")
        }
        "$geoNear" => at_limit("distanceField") || at_limit("includeLocs"),
        _ => false,
    };
    refused.then(|| Fallback::mongo(5_984_700, PATH_LIMIT).with_folded(false))
}

/// Run one stage, and refuse documents it nested too deep to walk.
fn apply_stage(
    name: &str,
    spec: &Bson,
    docs: Vec<Document>,
    vars: &Vars,
    coll: Option<&Collation>,
) -> R<Vec<Document>> {
    // `$densify` makes its partitions' paths before it reads a document.
    if !docs.is_empty() || name == "$densify" {
        if let Some(refused) = run_path_refusal(name, spec) {
            if !docs.is_empty() || partition_at_path_limit(spec) {
                return Err(refused);
            }
        }
    }
    let out = run_stage(name, spec, docs, vars, coll)?;
    // The others hand on what they were given.
    if !matches!(
        name,
        "$match" | "$limit" | "$skip" | "$count" | "$unset" | "$sort" | "$unwind"
    ) {
        crate::depth::check_stage(&out)?;
    }
    Ok(out)
}

fn run_stage(
    name: &str,
    spec: &Bson,
    mut docs: Vec<Document>,
    vars: &Vars,
    coll: Option<&Collation>,
) -> R<Vec<Document>> {
    match name {
        "$match" => {
            let Bson::Document(q) = spec else {
                return Err(Fallback::Defer);
            };
            // An error the expression evaluator did not stamp is the
            // matcher's, and mongod raises those while PARSING the filter,
            // with no pipeline wrapper (`{$and: {}}` is a bare "$and argument
            // must be an array"; measured 8.2.11, 2026-10-22).
            let parse_error = |f: Fallback| match f.folded_verdict() {
                None if f.as_mongo().is_some() => f.bare(),
                _ => f,
            };
            let mut out = Vec::new();
            for d in docs {
                deadline::check()?;
                crate::depth::check_matched(&d, q)?;
                if query::matches(&d, q, vars, coll).map_err(parse_error)? {
                    out.push(d);
                }
            }
            Ok(out)
        }
        "$limit" => {
            let n = stage_nonneg_int(spec)?;
            if n == 0 {
                return Err(Fallback::Defer); // Python raises 15958 "the limit must be positive"
            }
            docs.truncate(n);
            Ok(docs)
        }
        "$skip" => {
            let n = stage_nonneg_int(spec)?;
            Ok(if n >= docs.len() {
                Vec::new()
            } else {
                docs.split_off(n)
            })
        }
        "$count" => {
            let Bson::String(field) = spec else {
                return Err(Fallback::Defer); // Python raises on non-string (40156)
            };
            // empty (40157) / $-prefixed (40158) / dotted (40160) / "_id" (15948).
            if field.is_empty() || field.starts_with('$') || field.contains('.') || field == "_id" {
                return Err(Fallback::Defer);
            }
            // No input, no output: `$count` is a `$group` with a null `_id`,
            // which emits nothing for nothing. mongod 8.2.11 answers `[]`,
            // and `{n: 0}` here also put a phantom row in every `$lookup` /
            // `$unionWith` / `$facet` sub-pipeline that counted no match.
            if docs.is_empty() {
                return Ok(Vec::new());
            }
            let mut out = Document::new();
            out.insert(
                field.clone(),
                int_to_bson(docs.len() as i128).ok_or(Fallback::Defer)?,
            );
            Ok(vec![out])
        }
        "$project" => {
            let sd = spec_doc(spec)?;
            if sd.is_empty() {
                return Err(Fallback::Defer); // Python raises 51272 (needs >= 1 field)
            }
            map_docs(docs, |d| project_one(&d, sd, vars))
        }
        "$addFields" | "$set" => map_docs(docs, |d| add_fields_one(d, spec_doc(spec)?, vars)),
        "$unset" => {
            let paths_list = unset_paths(spec)?;
            map_docs(docs, |mut d| {
                for p in &paths_list {
                    paths::unset_path(&mut d, p);
                }
                Ok(d)
            })
        }
        "$replaceRoot" => {
            let Bson::Document(s) = spec else {
                return Err(Fallback::Defer);
            };
            let Some(new_root) = s.get("newRoot") else {
                return Err(Fallback::Defer);
            };
            map_docs(docs, |d| {
                replace_root_one(&d, new_root, vars, "'newRoot' expression")
            })
        }
        "$replaceWith" => map_docs(docs, |d| {
            replace_root_one(&d, spec, vars, "'replacement document'")
        }),
        "$sort" => sort_stage(docs, spec),
        "$_secantusSortKey" => sort_key_stage(docs, spec, vars),
        "$_secantusRelease" => Ok(docs.into_iter().map(released).collect()),
        "$_secantusScore" => crate::hybrid::score_stage(docs, spec, vars),
        "$_secantusSetMetadata" => crate::hybrid::set_metadata_stage(docs, spec, vars),
        // A one-for-one stage that makes new documents (`$replaceRoot`),
        // run so the score metadata, and the hidden `fields` the command
        // layer names (a sort key, the `$geoNear` metadata), stay with each
        // document, as mongod's metadata does (RM-520).
        "$_secantusCarry" => {
            let carry = spec.as_document().ok_or(Fallback::Defer)?;
            let inner = carry.get_document("stage").map_err(|_| Fallback::Defer)?;
            let (inner_name, inner_spec) = inner.iter().next().ok_or(Fallback::Defer)?;
            let fields: Vec<String> = match carry.get("fields") {
                None => Vec::new(),
                Some(Bson::Array(fields)) => fields
                    .iter()
                    .map(|f| f.as_str().map(str::to_string).ok_or(Fallback::Defer))
                    .collect::<R<_>>()?,
                Some(_) => return Err(Fallback::Defer),
            };
            let kept = crate::hybrid::take_metadata(&docs);
            let carried: Vec<Vec<Option<Bson>>> = docs
                .iter()
                .map(|d| fields.iter().map(|f| d.get(f).cloned()).collect())
                .collect();
            // The metadata is not part of `$$ROOT`, which a new root built
            // around it must not hold.
            // Unless the stage reads the metadata (a user's `newRoot` of
            // `{$meta: "score"}`, rewritten to the hidden field).
            let reads = {
                let text = format!("{inner_spec:?}");
                text.contains(crate::hybrid::SCORE) || text.contains(crate::hybrid::SCORE_DETAILS)
            };
            let docs = docs
                .into_iter()
                .map(|mut d| {
                    if !reads {
                        d.remove(crate::hybrid::SCORE);
                        d.remove(crate::hybrid::SCORE_DETAILS);
                    }
                    d
                })
                .collect();
            let out = apply_stage(inner_name, inner_spec, docs, vars, coll)?;
            let mut out = crate::hybrid::restore_metadata(out, kept)?;
            for (d, values) in out.iter_mut().zip(carried) {
                for (f, v) in fields.iter().zip(values) {
                    if let Some(v) = v {
                        d.insert(f.clone(), v);
                    }
                }
            }
            Ok(out)
        }
        // Where the caller's pushdown rule moves between mongod's engines.
        crate::sbe::ENGINE_STAGE => {
            crate::sbe::set_active(matches!(spec, Bson::Boolean(true)));
            Ok(docs)
        }
        "$_secantusFusePrep" => crate::hybrid::fuse_prep_stage(docs, spec),
        "$_secantusFuse" => crate::hybrid::fuse_stage(docs, spec, vars),
        "$unwind" => unwind_stage(docs, spec),
        "$group" => group::group_stage(spec, &docs, vars),
        "$sortByCount" => group::sort_by_count_stage(spec, &docs, vars),
        "$bucket" => group::bucket_stage(spec, &docs, vars),
        "$bucketAuto" => group::bucket_auto_stage(spec, &docs, vars),
        "$redact" => redact_stage(spec, docs, vars),
        // Passes each document on; what it is for is that mongod's
        // optimizer moves nothing across it (the command layer keeps that).
        INHIBIT_OPTIMIZATION => Ok(docs),
        "$facet" => facet_stage(spec, docs, vars, coll),
        "$densify" => densify::densify_stage(spec, &docs),
        "$fill" => fill::fill_stage(spec, docs, vars),
        "$setWindowFields" => windowfields::set_window_fields_stage(spec, docs, vars),
        "$_internalSetWindowFields" => {
            let mut out = Vec::with_capacity(docs.len());
            windowfields::internal_set_window_fields_each(
                spec,
                docs,
                vars,
                None,
                None,
                None,
                &mut |d| {
                    out.push(d);
                    Ok(())
                },
            )?;
            Ok(out)
        }
        // storage-backed ($lookup/$geoNear/$out/$merge) / $sample / … -> Python.
        _ => Err(Fallback::Defer),
    }
}

/// The `$sort` mongod puts in front of a `$setWindowFields` (its
/// `partitionBy` value, then its `sortBy`), counted against the sort budget
/// and spilled, or refused, as any blocking sort is (RM-315). Returns each
/// document's place in `docs` in the order that sort leaves them -- ties in
/// the C++ library's `std::sort` order, or as the runs of a spilled sort
/// merge them (RM-527) -- or `None` when the stage sorts on nothing.
fn window_sort_budget(
    docs: &[Document],
    spec: &Bson,
    vars: &Vars,
    source: crate::sorter::SortSource,
    fields: Option<&std::collections::BTreeSet<String>>,
    sizes: Option<&[usize]>,
) -> R<Option<Vec<usize>>> {
    let Some(keys) = WindowKeys::of(spec)? else {
        return Ok(None);
    };
    let mut items: Vec<(Vec<Bson>, Document)> = Vec::with_capacity(docs.len());
    for d in docs {
        items.push((keys.of_doc(d, vars)?, d.clone()));
    }
    let cmp = |a: &[Bson], b: &[Bson]| keys.cmp(a, b);
    let sizing = window_sizing(source, fields, sizes);
    crate::sorter::blocking_sort_order(items, &cmp, &sizing).map(Some)
}

fn window_sizing<'a>(
    source: crate::sorter::SortSource,
    fields: Option<&'a std::collections::BTreeSet<String>>,
    sizes: Option<&'a [usize]>,
) -> crate::sorter::Sizing<'a> {
    crate::sorter::Sizing {
        made: Some(&crate::sorter::NOTHING_MADE),
        beside: None,
        sizes,
        source,
        fields,
        budget: crate::memlimit::budgets().sort,
        added: None,
    }
}

/// What a `$setWindowFields` sorts by: its partition, then its `sortBy`.
struct WindowKeys {
    by: Option<Bson>,
    sort: Vec<(String, bool)>,
}

impl WindowKeys {
    /// `None`: nothing.
    fn of(spec: &Bson) -> R<Option<WindowKeys>> {
        let Some(spec) = spec.as_document() else {
            return Ok(None);
        };
        let by = spec.get("partitionBy").cloned();
        let sort = match spec.get("sortBy") {
            Some(by @ Bson::Document(_)) => sort_fields(by)?,
            _ => Vec::new(),
        };
        Ok((by.is_some() || !sort.is_empty()).then_some(WindowKeys { by, sort }))
    }

    fn of_doc(&self, d: &Document, vars: &Vars) -> R<Vec<Bson>> {
        let mut keys = Vec::with_capacity(self.sort.len() + 1);
        if let Some(by) = &self.by {
            keys.push(crate::expressions::evaluate(d, by, vars).unwrap_or(Bson::Null));
        }
        keys.extend(sort_key_values(d, &self.sort)?);
        Ok(keys)
    }

    fn cmp(&self, a: &[Bson], b: &[Bson]) -> Ordering {
        let offset = usize::from(self.by.is_some());
        if offset == 1 {
            let c = order::cmp(&a[0], &b[0]);
            if c != Ordering::Equal {
                return c;
            }
        }
        for (i, (_, rev)) in self.sort.iter().enumerate() {
            let c = order::cmp(&a[i + offset], &b[i + offset]);
            let c = if *rev { c.reverse() } else { c };
            if c != Ordering::Equal {
                return c;
            }
        }
        Ordering::Equal
    }
}

/// Whether a `$setWindowFields`' partition is computed: an `$addFields` in
/// front of its sort, which the sort cannot go ahead of.
fn computed_partition(spec: &Bson) -> bool {
    let by = spec.as_document().and_then(|s| s.get("partitionBy"));
    by.is_some_and(|by| {
        !matches!(by, Bson::String(p) if p.starts_with('$') && !p.starts_with("$$"))
            && !is_constant_expression(by, &[])
    })
}

/// The sorter of the `$sort` in front of a `$setWindowFields` behind the
/// stages `before`; `None`: the documents come in order.
fn window_sort_source(
    before: &[Bson],
    leading: Option<(bool, bool)>,
    computed: bool,
) -> Option<crate::sorter::SortSource> {
    // The sort key the command layer writes in front (RM-520) is that
    // `$sort`'s, no stage of mongod's.
    let first = before.iter().all(|st| {
        matches!(
            stage_name_of(st),
            "$match" | "$_secantusSortKey" | crate::sbe::ENGINE_STAGE
        )
    });
    match leading {
        _ if computed => Some(crate::sorter::SortSource::Modified),
        Some((false, _)) if first => None,
        Some((true, _)) if first => Some(crate::sorter::SortSource::QueryLayer),
        _ => Some(sort_source(before)),
    }
}

/// The `$sort` in front of a `$setWindowFields`, over an input pulled a few
/// documents at a time ([`crate::pulled`]).
pub struct WindowSort {
    keys: WindowKeys,
    spec: Bson,
    before: Vec<Bson>,
    source: crate::sorter::SortSource,
    computed: bool,
    /// What the pipeline reads of each document it scans.
    scanned: Option<std::collections::BTreeSet<String>>,
    /// No query layer is there to run the sort of a `$facet`'s pipeline.
    in_facet: bool,
}

impl WindowSort {
    /// Of the stage at `at` of `pipeline`. `leading` as [`leading_sort`]
    /// takes it. `None`: the documents are taken as they come.
    pub fn of_stage(
        pipeline: &[Bson],
        at: usize,
        leading: Option<(bool, bool)>,
    ) -> R<Option<WindowSort>> {
        let spec = pipeline[at]
            .as_document()
            .and_then(|d| d.get("$setWindowFields"))
            .ok_or(Fallback::Defer)?;
        let before = &pipeline[..at];
        let computed = computed_partition(spec);
        let (Some(keys), Some(source)) = (
            WindowKeys::of(spec)?,
            window_sort_source(before, leading, computed),
        ) else {
            return Ok(None);
        };
        Ok(Some(WindowSort {
            keys,
            spec: spec.clone(),
            before: before.to_vec(),
            source,
            computed,
            scanned: group::downstream_fields(pipeline),
            in_facet: false,
        }))
    }

    /// It sorts in a `$facet`, whose documents are of the fields all its
    /// pipelines read: `None`, all of them.
    pub fn in_facet(&mut self, reads: Option<std::collections::BTreeSet<String>>) {
        self.scanned = reads;
        self.in_facet = true;
    }

    /// What each of `docs` counts for the sort and for the window's cache,
    /// where a stage before them changed its storage (`stores`) or the sort
    /// sets its key ([`window_storage`]).
    fn sizes(
        &self,
        docs: &[Document],
        stores: Option<Vec<docstore::Stored>>,
        vars: &Vars,
    ) -> Option<(Vec<usize>, Vec<usize>)> {
        let read = |docs: &[Document]| {
            docs.iter()
                .map(|d| {
                    docstore::Stored::read(match &self.scanned {
                        Some(f) => memlimit::fields_size(d, f) - memlimit::DOCUMENT_OVERHEAD,
                        None => memlimit::bson_len(d),
                    })
                })
                .collect()
        };
        window_storage(
            &self.spec,
            docs,
            &self.before,
            Some(self.source),
            self.computed,
            !self.in_facet,
            vars,
            stores,
            &read,
        )
    }

    pub fn compare(&self, a: &[Bson], b: &[Bson]) -> Ordering {
        self.keys.cmp(a, b)
    }

    /// Its sorter. `cmp`: [`Self::compare`].
    pub fn sorter<'a>(
        &'a self,
        cmp: &'a dyn Fn(&[Bson], &[Bson]) -> Ordering,
    ) -> crate::sorter::Sorter<'a> {
        let fields = match self.source {
            crate::sorter::SortSource::QueryLayer => None,
            _ => self.scanned.as_ref(),
        };
        crate::sorter::Sorter::packing(cmp, window_sizing(self.source, fields, None), None)
    }

    /// Give `docs` to its `sorter`.
    pub fn add(
        &self,
        sorter: &mut crate::sorter::Sorter,
        docs: Vec<Document>,
        stores: Option<Vec<docstore::Stored>>,
        vars: &Vars,
    ) -> R<()> {
        let sizes = self.sizes(&docs, stores, vars);
        for (at, doc) in docs.into_iter().enumerate() {
            if let Some(by) = &self.keys.by {
                expressions::evaluate(&doc, by, vars)?;
            }
            let size = sizes.as_ref().map(|(sort, _)| sort[at]);
            let key = self.keys.of_doc(&doc, vars)?;
            sorter.add(key, crate::sorter::Body::Doc(doc), size)?;
        }
        Ok(())
    }

    /// The next document of what its sorter gave, and what the window's
    /// cache counts for it, where that is not read off it.
    pub fn next(
        &self,
        sorted: &mut crate::sorter::Sorted,
        vars: &Vars,
    ) -> R<Option<(Document, Option<usize>)>> {
        let Some((_, body, _)) = sorted.next(&|a, b| self.compare(a, b))? else {
            return Ok(None);
        };
        let doc = match body {
            crate::sorter::Body::Doc(doc) => doc,
            crate::sorter::Body::Raw(bytes) | crate::sorter::Body::Packed(bytes, _) => {
                crate::bsondoc::from_bytes(&bytes).map_err(|_| Fallback::Defer)?
            }
        };
        let size = self
            .sizes(std::slice::from_ref(&doc), None, vars)
            .and_then(|(_, cache)| cache.first().copied());
        Ok(Some((doc, size)))
    }
}

/// The order of `docs`, about to reach the first `$unwind` (at `at`), once
/// sorted by the `$setWindowFields` behind it whose `$sort` mongod 8.2.11
/// hoists ahead of that `$unwind` (`hoists_to_front`): ties in the build's
/// `std::sort` order. `None` when no such window follows.
///
/// The window's own sort, run on the unwound documents, still holds the
/// sort budget; a sort that spills merges its runs in an order this one
/// does not model.
fn hoisted_window_order(
    docs: &[Document],
    pipeline: &[Bson],
    at: usize,
    vars: &Vars,
) -> R<Option<Vec<usize>>> {
    let Some(k) = pipeline[at..].iter().position(|st| {
        !matches!(
            stage_name_of(st),
            "$match" | "$sort" | "$unwind" | crate::sbe::ENGINE_STAGE
        )
    }) else {
        return Ok(None);
    };
    let k = at + k;
    if stage_name_of(&pipeline[k]) != "$setWindowFields" {
        return Ok(None);
    }
    let Some(spec) = pipeline[k]
        .as_document()
        .and_then(|d| d.get_document("$setWindowFields").ok())
    else {
        return Ok(None);
    };
    let by = spec
        .get("partitionBy")
        .filter(|by| !is_constant_expression(by, &[]));
    if by.is_some_and(
        |by| !matches!(by, Bson::String(p) if p.starts_with('$') && !p.starts_with("$$")),
    ) {
        return Ok(None); // a computed partition: its `$addFields` stays in front
    }
    if !hoists_to_front(&pipeline[..k], by, spec.get_document("sortBy").ok()) {
        return Ok(None);
    }
    let sort = match spec.get("sortBy") {
        Some(Bson::Document(d)) => sort_fields(&Bson::Document(d.clone()))?,
        _ => Vec::new(),
    };
    if by.is_none() && sort.is_empty() {
        return Ok(None);
    }
    let mut keys: Vec<Vec<Bson>> = Vec::with_capacity(docs.len());
    for d in docs {
        let mut key = Vec::with_capacity(sort.len() + 1);
        if let Some(by) = by {
            key.push(crate::expressions::evaluate(d, by, vars).unwrap_or(Bson::Null));
        }
        key.extend(sort_key_values(d, &sort)?);
        keys.push(key);
    }
    let offset = usize::from(by.is_some());
    let cmp = |a: usize, b: usize| {
        let (ka, kb) = (&keys[a], &keys[b]);
        if offset == 1 {
            let c = order::cmp(&ka[0], &kb[0]);
            if c != Ordering::Equal {
                return c;
            }
        }
        for (i, (_, rev)) in sort.iter().enumerate() {
            let c = order::cmp(&ka[i + offset], &kb[i + offset]);
            let c = if *rev { c.reverse() } else { c };
            if c != Ordering::Equal {
                return c;
            }
        }
        Ordering::Equal
    };
    Ok(Some(crate::sorter::std_sort_order(docs.len(), &cmp)))
}

/// The temporary field a computed `partitionBy` is evaluated into
/// (`$setWindowFields`' own `$addFields`).
/// `$_internalInhibitOptimization`: a stage that passes each document on,
/// and that mongod's optimizer moves no stage across and keeps out of the
/// query (`DocumentSourceInternalInhibitOptimization`).
pub const INHIBIT_OPTIMIZATION: &str = "$_internalInhibitOptimization";

const PARTITION_KEY: &str = "__internal_setWindowFields_partition_key";

/// What the documents a `$setWindowFields` takes count, as the stages
/// mongod parses it into leave them (RM-408): a computed partition's
/// `$addFields` reads the fields its expression names and adds the key;
/// a pipeline `$sort` -- not the query layer's, and not one that moves
/// ahead of an `$unwind` to the front -- attaches the sort key as metadata,
/// as the sort a rank function reads does. `None` when every document is
/// as it was read and the stage changes none of them: the caller's own
/// sizing holds. Otherwise each document's size for the sort
/// (`memUsageForSorter`) and for the partition cache
/// (`getApproximateSize`).
#[allow(clippy::too_many_arguments)]
fn window_storage(
    spec: &Bson,
    docs: &[Document],
    before: &[Bson],
    source: Option<crate::sorter::SortSource>,
    computed: bool,
    hoists: bool,
    vars: &Vars,
    stores: Option<Vec<docstore::Stored>>,
    read_stores: &dyn Fn(&[Document]) -> Vec<docstore::Stored>,
) -> Option<(Vec<usize>, Vec<usize>)> {
    use crate::sorter::SortSource;
    let spec = spec.as_document()?;
    let by = spec
        .get("partitionBy")
        .filter(|by| !is_constant_expression(by, &[]));
    let sort_by = spec.get_document("sortBy").ok();
    let sorts = by.is_some() || sort_by.is_some();
    let hoisted = hoists && !computed && hoists_to_front(before, by, sort_by);
    let pipeline_sort = sorts
        && !hoisted
        && matches!(
            source,
            Some(SortSource::Stored | SortSource::Modified | SortSource::Unwound)
        );
    let keyed =
        sorts && (pipeline_sort || windowfields::reads_sort_key(&Bson::Document(spec.clone())));
    if stores.is_none() && !computed && !pipeline_sort {
        return None;
    }
    let mut st = stores.unwrap_or_else(|| read_stores(docs));
    for (s, d) in st.iter_mut().zip(docs) {
        if let (true, Some(by)) = (computed, by) {
            for f in docstore::paths_read([by]) {
                s.read_path(d, f);
            }
            let key = match expressions::evaluate(d, by, vars) {
                Ok(Bson::Undefined) | Err(_) => None,
                Ok(v) => Some(v),
            };
            s.set_field(PARTITION_KEY, key.as_ref().map_or(0, docstore::held));
        }
        if keyed {
            let key = windowfields::sort_key(d, by, sort_by, vars);
            s.set_metadata(memlimit::SORT_KEY_METADATA + memlimit::classic_size(&key));
        }
    }
    Some((
        st.iter().map(docstore::Stored::for_sorter).collect(),
        st.iter().map(docstore::Stored::approximate).collect(),
    ))
}

/// Whether the `$sort` a window runs behind moves to the front of the
/// pipeline, where the query layer runs it: past `$match`es, and past each
/// `$unwind` whose path it does not sort on (measured 8.2.11:
/// `[{$unwind: "$s"}, {$setWindowFields: {sortBy: {n: 1}, ...}}]` lists
/// no `$sort`).
fn hoists_to_front(before: &[Bson], by: Option<&Bson>, sort_by: Option<&Document>) -> bool {
    let mut keys: Vec<&str> = sort_by
        .map(|s| s.keys().map(String::as_str).collect())
        .unwrap_or_default();
    if let Some(Bson::String(p)) = by {
        keys.push(p.trim_start_matches('$'));
    }
    let overlaps = |a: &str, b: &str| {
        a == b || a.starts_with(&format!("{b}.")) || b.starts_with(&format!("{a}."))
    };
    // A `$sort` in front goes too, the window's replacing it.
    for st in before {
        if let Some(Bson::Document(sort)) = st.as_document().and_then(|d| d.get("$sort")) {
            keys.extend(sort.keys().map(String::as_str));
        }
    }
    before.iter().all(|st| match stage_name_of(st) {
        "$match" | "$sort" | crate::sbe::ENGINE_STAGE => true,
        "$unwind" => st
            .as_document()
            .and_then(|d| d.get("$unwind"))
            .and_then(|spec| unwind_spec(spec).ok())
            .is_some_and(|(path, _, index)| {
                keys.iter().all(|k| {
                    !overlaps(k, &path) && index.as_deref().is_none_or(|ix| !overlaps(k, ix))
                })
            }),
        _ => false,
    })
}

/// Whether an `$addFields` / `$set` stores `$$ROOT` itself in a field: the
/// field then holds the input's own storage, sort-key metadata and all, as
/// a root built around it does (RM-1099). Measured 8.2.11: `{docs:
/// "$$ROOT"}`, `{docs: ["$$ROOT"]}`, `{docs: {a: "$$ROOT"}}` and a dotted
/// field each add the query's 311 bytes a document. Only these forms, which
/// `docstore::produced_over` builds from the storage; an operator that
/// returns it (`$ifNull`, `$cond`) or makes a new document of it
/// (`$mergeObjects`) is not modelled.
fn holds_root(name: &str, spec: &Bson) -> bool {
    fn holds(value: &Bson) -> bool {
        match value {
            root if docstore::is_root(root) => true,
            Bson::Array(a) => a.iter().any(holds),
            Bson::Document(d) => {
                !d.keys().next().is_some_and(|k| k.starts_with('$')) && d.values().any(holds)
            }
            _ => false,
        }
    }
    matches!(name, "$addFields" | "$set")
        && spec.as_document().is_some_and(|d| d.values().any(holds))
}

/// Whether a stage ahead counts the storage of the documents it takes.
/// Whether the caller wants the storages the pipeline ends with
/// ([`keep_left_stores`]): a later stage, outside the pipeline, counts them.
fn keeps_stores() -> bool {
    KEEP_LEFT.with(std::cell::Cell::get)
}

fn counts_storage(rest: &[Bson]) -> bool {
    rest.iter().any(|st| {
        matches!(
            stage_name_of(st),
            "$sort" | "$setWindowFields" | "$_internalSetWindowFields"
        )
    })
}

/// The place each of `docs` takes once `$sort`ed by `spec` (stable): the
/// input index of each output, in output order.
fn stable_order(docs: &[Document], spec: &Bson) -> R<Vec<usize>> {
    let fields = sort_fields(spec)?;
    let keys = docs
        .iter()
        .map(|d| sort_key_values(d, &fields))
        .collect::<R<Vec<_>>>()?;
    let mut order: Vec<usize> = (0..docs.len()).collect();
    order.sort_by(|&a, &b| {
        for (i, (_, rev)) in fields.iter().enumerate() {
            let c = order::cmp(&keys[a][i], &keys[b][i]);
            let c = if *rev { c.reverse() } else { c };
            if c != Ordering::Equal {
                return c;
            }
        }
        Ordering::Equal
    });
    Ok(order)
}

/// Run `name` over `docs` a document at a time, carrying each one's
/// storage through it ([`docstore`]). `tracks`: the stage's place, when
/// it notes which input each output came from (RM-326).
fn stored_stage(
    name: &str,
    spec: &Bson,
    docs: Vec<Document>,
    mut stores: Vec<docstore::Stored>,
    vars: &Vars,
    coll: Option<&Collation>,
) -> R<(Vec<Document>, Vec<docstore::Stored>, Vec<usize>)> {
    if matches!(name, "$limit" | "$skip")
        || name == crate::sbe::ENGINE_STAGE
        || name == INHIBIT_OPTIMIZATION
    {
        let n = docs.len();
        let out = apply_stage(name, spec, docs, vars, coll)?;
        if name == "$skip" {
            stores.drain(..n - out.len());
        } else {
            stores.truncate(out.len());
        }
        return Ok((out, stores, Vec::new()));
    }
    let inclusion = match name {
        "$project" => spec.as_document().and_then(docstore::Inclusion::parse),
        _ => None,
    };
    let exclusion = match (name, &inclusion) {
        ("$project", None) => spec.as_document().and_then(exclusion_paths),
        _ => None,
    };
    // The fields a `$match` reads by name; it takes the whole document when it
    // reads anything else.
    let matched = (name == "$match")
        .then(|| {
            let mut fields = std::collections::BTreeSet::new();
            group::collect_match_fields(spec, &mut fields).then_some(fields)
        })
        .flatten();
    let mut out = Vec::with_capacity(docs.len());
    let mut kept = Vec::with_capacity(docs.len());
    let mut each = Vec::with_capacity(docs.len());
    for (d, s) in docs.into_iter().zip(stores) {
        let one = apply_stage(name, spec, vec![d.clone()], vars, coll)?;
        each.push(one.len());
        match name {
            "$unwind" => kept.extend(unwound_storage(spec, &d, s, &one)?),
            "$addFields" | "$set" => {
                if let [o] = one.as_slice() {
                    kept.push(added_storage(spec, &d, s, o));
                }
            }
            "$unset" => {
                if let [o] = one.as_slice() {
                    kept.push(excluded_storage(&unset_paths(spec)?, &d, s, o));
                }
            }
            // The score the stage sets makes the document carry metadata
            // (`MetadataHolder`) beside its fields, and the expressions it
            // evaluates read their fields into its cache.
            "$_secantusSetMetadata" => {
                if let [o] = one.as_slice() {
                    let mut s = s;
                    let held: usize = spec.as_document().map_or(0, |m| {
                        for (_, expr) in m {
                            read_by_metadata(&mut s, &d, expr);
                        }
                        m.iter()
                            .filter_map(|(k, expr)| {
                                let hidden = match k.as_str() {
                                    "score" => crate::hybrid::SCORE,
                                    _ => crate::hybrid::SCORE_DETAILS,
                                };
                                // mongod parses a nested object of constants
                                // (`Expression::parseObject`) and the optimizer
                                // folds it into a `$const`, a document the
                                // object's `evaluate` built field by field: not
                                // the `Value` over BSON a `$const` the user wrote
                                // is (RM-10011).
                                o.get(hidden)
                                    .map(|v| s.produced_size_reading(&unfolded_constants(expr), v))
                            })
                            .sum()
                    });
                    s.set_metadata(memlimit::SORT_KEY_METADATA + held);
                    // `MutableDocument` cloned the storage to set it.
                    s.mark_modified();
                    kept.push(s);
                }
            }
            // `$score`: mongod's `$setMetadata` of the score (and, with
            // `scoreDetails`, of its details), around the wrapping that
            // hands the original document on.
            "$_secantusScore" => {
                if let [o] = one.as_slice() {
                    let mut s = s;
                    if let Some(expr) = spec.as_document().and_then(|m| m.get("score")) {
                        read_by_metadata(&mut s, &d, expr);
                    }
                    let held: usize = [crate::hybrid::SCORE, crate::hybrid::SCORE_DETAILS]
                        .iter()
                        .filter_map(|k| o.get(*k))
                        .map(|v| memlimit::VALUE + docstore::produced_held(&Bson::Null, v))
                        .sum();
                    s.set_metadata(memlimit::SORT_KEY_METADATA + held);
                    kept.push(s);
                }
            }
            "$project" => match (one.as_slice(), &inclusion, &exclusion) {
                ([o], Some(inc), _) => kept.push(inc.apply(&d, &s, o, vars)),
                ([o], None, Some(paths)) => kept.push(excluded_storage(paths, &d, s, o)),
                _ => {}
            },
            "$replaceRoot" | "$replaceWith" => {
                if let [o] = one.as_slice() {
                    kept.push(replaced_storage(name, spec, &d, s, o));
                }
            }
            // mongod matches the BSON of the fields the filter names, each read
            // into the document's cache for it (`documentToBsonWithDeps`;
            // measured 8.2.11, 2026-12-29).
            "$match" => {
                let mut s = s;
                for f in matched.iter().flatten() {
                    s.read_field(&d, f);
                }
                kept.extend(std::iter::repeat_n(s, one.len()));
            }
            "$redact" => {
                if !one.is_empty() {
                    kept.extend(redacted_storage(&d, spec, &redact_vars(vars), s)?);
                }
            }
            _ => kept.extend(std::iter::repeat_n(s, one.len())),
        }
        out.extend(one);
    }
    Ok((out, kept, each))
}

/// The storage of what `$redact` makes of `doc`, stored as `s`: `s` itself,
/// what the expression reads in its cache, for a document it keeps, and one
/// built field by field for a document it descends into; `None` for one it
/// prunes. Measured 8.2.11, 2026-12-29: `{_id, g, k, p}` of 136 bytes sorts
/// as 248 kept by a constant, 369 kept by a test of `$g` and 497 descended
/// into.
fn redacted_storage(
    doc: &Document,
    spec: &Bson,
    vars: &Vars,
    mut s: docstore::Stored,
) -> R<Option<docstore::Stored>> {
    match redact_decide(doc, spec, vars)? {
        Decision::Keep => {
            for path in docstore::paths_read([spec]) {
                s.read_path(doc, path);
            }
            Ok(Some(s))
        }
        Decision::Descend => {
            let mut out = docstore::Stored::built();
            out.copy_metadata_from(&s);
            for (k, v) in doc.iter().filter(|(k, _)| !docstore::is_metadata(k)) {
                if let Some(held) = redacted_held(v, spec, vars)? {
                    out.add_field(k, held);
                }
            }
            Ok(Some(out))
        }
        _ => Ok(None),
    }
}

/// What the value `$redact` makes of `v`, met in a document it descends
/// into, holds beyond its own `Value`; `None`: it prunes `v`.
fn redacted_held(v: &Bson, spec: &Bson, vars: &Vars) -> R<Option<usize>> {
    match v {
        Bson::Document(sub) => {
            let read = docstore::Stored::read_whole(sub);
            Ok(match redacted_storage(sub, spec, vars, read)? {
                Some(s) if s.modified() => Some(s.approximate()),
                // Kept as it was read, which its own BSON says.
                Some(_) => Some(docstore::held(v)),
                None => None,
            })
        }
        Bson::Array(items) => {
            let mut held = memlimit::RC_VECTOR;
            for item in items {
                if let Some(h) = redacted_held(item, spec, vars)? {
                    held += memlimit::VALUE + h;
                }
            }
            Ok(Some(held))
        }
        _ => Ok(Some(docstore::held(v))),
    }
}

/// `expr` as `Expression::parseObject` leaves it before the optimizer folds
/// each nested object whose fields are constants into a `$const`: the
/// object itself. The `$setMetadata` stages a hybrid search stage desugars
/// into carry only constants of that kind, written in their folded form.
fn unfolded_constants(expr: &Bson) -> Bson {
    match expr {
        Bson::Document(d) if d.len() == 1 && matches!(d.get("$const"), Some(Bson::Document(_))) => {
            d.get("$const").cloned().unwrap_or(Bson::Null)
        }
        Bson::Document(d) => Bson::Document(
            d.iter()
                .map(|(k, v)| (k.clone(), unfolded_constants(v)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// The fields an expression a `$setMetadata` evaluates reads from `doc`,
/// into the cache of its storage `s`; the hidden fields that stand for
/// metadata are no field.
fn read_by_metadata(s: &mut docstore::Stored, doc: &Document, expr: &Bson) {
    let paths = docstore::paths_read([expr]);
    for path in paths.iter().filter(|p| !p.starts_with("__secantus_")) {
        s.read_path(doc, path);
    }
}

/// How many documents a stage had read when it gave each of its outputs,
/// from how many it gave for each it read.
fn reads_of(each: &[usize]) -> Vec<usize> {
    each.iter()
        .enumerate()
        .flat_map(|(k, &n)| std::iter::repeat_n(k + 1, n))
        .collect()
}

/// What a top-level field of `doc` holds beyond its `Value`; a missing one
/// nothing.
fn field_held(doc: &Document, name: &str) -> usize {
    doc.get(name).map_or(0, docstore::held)
}

/// The storages of what `$unwind` makes of `input` (`UnwindProcessor`):
/// it reads the path's field into the input's cache, and each document
/// an array gives sets it -- an array element, or nothing for an empty
/// array kept -- and the index, on its own copy of that storage.
fn unwound_storage(
    spec: &Bson,
    input: &Document,
    mut s: docstore::Stored,
    out: &[Document],
) -> R<Vec<docstore::Stored>> {
    let (path, _, index) = unwind_spec(spec)?;
    let top = path.split('.').next().unwrap_or_default();
    s.read_field(input, top);
    let array = matches!(nested(input, &path), Some(Bson::Array(_)));
    // An element of an array an expression built is a `Value` of its own
    // storage, which the field set to it shares (RM-539).
    let elements = (array && path == top)
        .then(|| s.take_elements(top, out.len()))
        .flatten();
    Ok(out
        .iter()
        .enumerate()
        .map(|(at, o)| {
            let mut c = s.clone();
            match &elements {
                Some(elements) => c.set_element(top, elements, at),
                None if array => c.set_field(top, field_held(o, top)),
                None => {}
            }
            if let Some(ix) = &index {
                let ix = ix.split('.').next().unwrap_or_default();
                c.set_field(ix, field_held(o, ix));
            }
            c
        })
        .collect())
}

/// The flag a `$replaceRoot` carries when it stands for a `$group` mongod
/// answers from a DISTINCT_SCAN (`$groupByDistinctScan`), which builds its
/// documents as [`replaced_storage`] says.
pub const GROUP_FROM_FIRST_DOCUMENT: &str = "_secantusGroupFromFirstDocument";

fn from_first_document(name: &str, spec: &Bson) -> bool {
    name == "$replaceRoot"
        && spec
            .as_document()
            .and_then(|d| d.get_bool(GROUP_FROM_FIRST_DOCUMENT).ok())
            == Some(true)
}

/// The storage of the document `$replaceRoot` / `$replaceWith` makes of
/// `input` (RM-539): a field path's sub-document is its own storage, which
/// the new root is (an element an `$unwind` took from an array an
/// expression built, as a `$documents` gives); an expression object builds
/// one; `$$ROOT` is the document itself. Any other new root is counted as
/// read BSON.
fn replaced_storage(
    name: &str,
    spec: &Bson,
    input: &Document,
    mut s: docstore::Stored,
    out: &Document,
) -> docstore::Stored {
    let root = match name {
        "$replaceRoot" => spec.as_document().and_then(|d| d.get("newRoot")),
        _ => Some(spec),
    };
    // A `$group` mongod answers from a DISTINCT_SCAN makes each group from
    // its first document (`GroupFromFirstDocumentTransformation`): room
    // for every field reserved, then each set as its expression built it
    // (measured 8.2.11: a `$sort` behind `{_id: "$_id"}` counts 213 bytes a
    // group, behind `{_id: "$_id", k: {$first: "$k"}}` 245, RM-1002).
    if let (Some(Bson::Document(exprs)), true) = (root, from_first_document(name, spec)) {
        let mut st = docstore::Stored::reserved(out.len());
        for (k, v) in out {
            let held = exprs
                .get(k)
                .map_or_else(|| docstore::held(v), |e| docstore::produced_held(e, v));
            st.add_field(k, held);
        }
        return st;
    }
    let metadata = (s.metadata(), s.sort_key().cloned());
    let found = match root {
        Some(root) if docstore::is_root(root) => return s,
        Some(Bson::String(p)) if p.starts_with('$') && !p.starts_with("$$") => {
            s.root(input, &p[1..])
        }
        Some(expr @ Bson::Document(_)) => {
            docstore::Stored::produced_root(expr, &Bson::Document(out.clone()), s)
        }
        _ => None,
    };
    // `ReplaceRootTransformation` copies the input's metadata onto the new
    // root (`copyMetaDataFrom`): the sort key the query attached is held by
    // the new root as well as by the document it wraps.
    let mut st = found.unwrap_or_else(|| docstore::Stored::read(memlimit::bson_len(out)));
    st.set_metadata(metadata.0);
    st.restore_sort_key(metadata.1);
    // `copyMetaDataFrom` writes to the new root, which a storage the input
    // still holds is cloned for.
    if matches!(root, Some(path @ Bson::String(_)) if !docstore::is_root(path)) {
        st.mark_modified();
    }
    st
}

/// The storage of what `$addFields` / `$set` makes of `input`
/// (`AddFieldsProjectionExecutor`): the first field's expression reads
/// from the input's storage, which the output still shares, then each
/// field is set on the output's own copy -- the expressions after the first
/// read from the input's, which the output no longer sees but for the
/// sub-documents the two still share (a field cached before the copy, and
/// not written since: reading inside it caches into the one storage). A
/// dotted field writes into a copy of the sub-document it names
/// ([`docstore::Stored::set_path`], RM-515).
fn added_storage(
    spec: &Bson,
    input: &Document,
    mut s: docstore::Stored,
    out: &Document,
) -> docstore::Stored {
    let Some(spec) = spec.as_document() else {
        return s;
    };
    // A sub-document in the spec is the paths below it (`{a: {b: 1}}` is
    // `{"a.b": 1}`): written into the sub-document the output has there.
    let flat: Document = crate::projection::flatten_projection_spec(spec)
        .map(|f| f.into_iter().collect())
        .unwrap_or_else(|_| spec.clone());
    let spec = &flat;
    let mut written: Vec<&str> = Vec::new();
    // The input as the stage began: a `$$ROOT` in an expression is a `Value`
    // that holds its storage, which the output no longer shares once it
    // writes (RM-1099).
    let root =
        holds_root("$addFields", &Bson::Document(spec.clone())).then(|| docstore::root_handle(&s));
    for (n, (k, expr)) in spec.iter().enumerate() {
        for path in docstore::paths_read([expr]) {
            if n == 0 {
                s.read_path(input, path);
            } else if let Some((top, rest)) = path.split_once('.') {
                if s.has_cached(top) && !written.contains(&top) {
                    s.read_nested(input, top, rest);
                }
            }
        }
        let top = k.split('.').next().unwrap_or_default();
        // A field set to a path the output's cache holds a sub-document at
        // shares that storage (a read of the input's own leaves none).
        let shares = |s: &mut docstore::Stored| match expr {
            Bson::String(p) if p.starts_with('$') && !p.starts_with("$$") => {
                let path = &p[1..];
                let from = path.split('.').next().unwrap_or_default();
                let seen = n == 0 || !written.contains(&from);
                seen && s.set_shared(k, path)
            }
            _ => false,
        };
        if top == k {
            if !shares(&mut s) {
                match (out.get(k), &root) {
                    (Some(v), Some(root)) => s.set_produced_over(k, expr, v, root),
                    (Some(v), None) => s.set_produced(k, expr, v),
                    (None, _) => s.set_field(k, 0),
                }
            }
        } else {
            // A `$mergeObjects` there copies the `Value`s the document's
            // cache holds.
            let merged_root = (root.is_none() && format!("{expr:?}").contains("$mergeObjects"))
                .then(|| docstore::root_handle(&s));
            let leaf = paths::get_path(out, k).map_or(0, |v| match (&root, &merged_root) {
                (Some(root), _) | (None, Some(root)) => docstore::produced_held_over(expr, v, root),
                _ => docstore::produced_held(expr, v),
            });
            s.set_path(Some(input), out, k, leaf);
        }
        written.push(top);
    }
    s
}

/// The storage of what `$unset` makes of a document a stage before it
/// changed: each field it names written as missing
/// (`MutableDocument::remove`), the BSON beneath still holding it.
/// The storage of what an exclusion projection (`$unset`, or a `$project`
/// that only excludes) makes of `input` (`ExclusionNode::applyProjection`,
/// 8.2): a copy of the input's storage with each excluded top-level field
/// removed (written empty), and a sub-document a path goes through
/// projected into a copy of its own storage with the field below removed
/// (RM-637).
fn excluded_storage(
    paths: &[String],
    input: &Document,
    mut s: docstore::Stored,
    out: &Document,
) -> docstore::Stored {
    // The fields removed at the top level first (`_projectedFields`), then
    // each child projection. The first write copies the input's storage,
    // so a child read of the input after a top-level removal caches its
    // field in the input's storage and not in the output's.
    let mut written = false;
    for path in paths.iter().filter(|p| !p.contains('.')) {
        s.set_field(path, field_held(out, path));
        written = true;
    }
    for path in paths.iter().filter(|p| p.contains('.')) {
        let top = path.split('.').next().unwrap_or_default();
        if written {
            s.cache_unread(input, top);
        }
        s.set_path(Some(input), out, path, docstore::REMOVED);
        written = true;
    }
    s
}

/// The paths an exclusion `$project` removes, flattened from its nested
/// form (`{e: {y: 0}}` is `e.y`); `None` unless every leaf is a false or a
/// zero (an inclusion, an expression or an operator is another projection).
/// Whether a projection flag keeps its field (`1`, `true`).
fn flag_kept(v: &Bson) -> bool {
    match v {
        Bson::Boolean(b) => *b,
        Bson::Int32(n) => *n != 0,
        Bson::Int64(n) => *n != 0,
        Bson::Double(n) => *n != 0.0,
        _ => false,
    }
}

pub(crate) fn exclusion_paths(spec: &Document) -> Option<Vec<String>> {
    fn walk(prefix: &str, d: &Document, out: &mut Vec<String>) -> bool {
        for (k, v) in d {
            if k.starts_with('$') {
                return false;
            }
            let path = if prefix.is_empty() {
                k.clone()
            } else {
                format!("{prefix}.{k}")
            };
            // `_id: <true>` beside an exclusion is the default it states.
            if prefix.is_empty() && k == "_id" && flag_kept(v) {
                continue;
            }
            let excluded = match v {
                Bson::Boolean(b) => !*b,
                Bson::Int32(n) => *n == 0,
                Bson::Int64(n) => *n == 0,
                Bson::Double(n) => *n == 0.0,
                Bson::Document(sub) if !sub.is_empty() => {
                    if !walk(&path, sub, out) {
                        return false;
                    }
                    continue;
                }
                _ => return false,
            };
            if !excluded {
                return false;
            }
            out.push(path);
        }
        true
    }
    let mut out = Vec::new();
    (walk("", spec, &mut out) && !out.is_empty()).then_some(out)
}

thread_local! {
    /// The `$sort` specs a `$setWindowFields` was parsed into, in the
    /// pipeline the caller runs next (`explain` runs the stages mongod
    /// parses it into).
    static WINDOW_SORTS: std::cell::RefCell<Vec<Document>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Puts the previous window sorts back when dropped.
pub struct WindowSorts(Vec<Document>);

impl Drop for WindowSorts {
    fn drop(&mut self) {
        let previous = std::mem::take(&mut self.0);
        WINDOW_SORTS.with(|w| *w.borrow_mut() = previous);
    }
}

/// While the guard lives, a `$sort` by one of `specs` is the sort a
/// `$setWindowFields` was parsed into, which attaches each document's sort
/// key. (`explain` also runs the pipeline cut short after that `$sort`, for
/// its own counts, so the window need not follow it.)
pub fn window_sorts(specs: Vec<Document>) -> WindowSorts {
    WindowSorts(WINDOW_SORTS.with(|w| std::mem::replace(&mut *w.borrow_mut(), specs)))
}

pub fn is_window_sort(spec: &Bson) -> bool {
    spec.as_document()
        .is_some_and(|spec| WINDOW_SORTS.with(|w| w.borrow().iter().any(|s| s == spec)))
}

/// Whether stage `name`'s effect on a document's storage is modelled
/// (`stored_stage`).
fn is_modelled(name: &str, spec: &Bson) -> bool {
    matches!(
        name,
        "$match"
            | "$unwind"
            | "$redact"
            | "$addFields"
            | "$set"
            | "$unset"
            | "$limit"
            | "$skip"
            | "$replaceRoot"
            | "$replaceWith"
            | "$_secantusSetMetadata"
            | "$_secantusScore"
    ) || name == crate::sbe::ENGINE_STAGE
        || name == INHIBIT_OPTIMIZATION
        || (name == "$project"
            && spec.as_document().is_some_and(|d| {
                docstore::Inclusion::parse(d).is_some() || exclusion_paths(d).is_some()
            }))
}

/// Whether the stage makes a new root out of an expression object, a
/// storage of its own (`$replaceRoot` / `$replaceWith`).
fn builds_new_root(name: &str, spec: &Bson) -> bool {
    match name {
        "$replaceRoot" => spec
            .as_document()
            .and_then(|d| d.get("newRoot"))
            .is_some_and(|r| {
                matches!(r, Bson::Document(e) if !e.keys().next().is_some_and(|k| k.starts_with('$')))
            }),
        "$replaceWith" => {
            matches!(spec, Bson::Document(e) if !e.keys().next().is_some_and(|k| k.starts_with('$')))
        }
        _ => false,
    }
}

/// The stages that take one document and give back at most one, which run
/// on each `$setWindowFields` output as it is made.
const PER_DOCUMENT: &[&str] = &[
    "$project",
    "$addFields",
    "$set",
    "$unset",
    "$replaceRoot",
    "$replaceWith",
    "$_secantusCarry",
    "$match",
];

/// Whether a stage reads one document at a time and nothing of the others,
/// so that it can run on some of them before the rest are made.
pub fn is_per_document(stage: &Bson) -> bool {
    stage
        .as_document()
        .filter(|d| d.len() == 1)
        .and_then(|d| d.keys().next())
        .is_some_and(|k| {
            PER_DOCUMENT.contains(&k.as_str()) || matches!(k.as_str(), "$unwind" | "$redact")
        })
}

/// The count of a `{$limit: n}` stage, for a positive whole `n`.
fn limit_of(stage: &Bson) -> Option<usize> {
    let n = match stage.as_document()?.get("$limit")? {
        Bson::Int32(n) => i64::from(*n),
        Bson::Int64(n) => *n,
        Bson::Double(d) if d.fract() == 0.0 && *d >= 1.0 && *d < 9.0e15 => *d as i64,
        _ => return None,
    };
    usize::try_from(n).ok().filter(|n| *n > 0)
}

thread_local! {
    /// The stages a caller runs after the pipeline `apply_pipeline` is
    /// given (the command layer splits a pipeline at its storage stages).
    static DOWNSTREAM: std::cell::RefCell<Vec<Bson>> = const { std::cell::RefCell::new(Vec::new()) };
}

thread_local! {
    /// Whether a stage after the pipeline `apply_pipeline` runs reads the
    /// sort key: an explain measuring a stage runs only the pipeline up to
    /// it (RM-893).
    static SORT_KEY_READ_AFTER: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Puts the previous [`SORT_KEY_READ_AFTER`] back when dropped.
pub struct SortKeyReadAfter(bool);

impl Drop for SortKeyReadAfter {
    fn drop(&mut self) {
        let previous = self.0;
        SORT_KEY_READ_AFTER.with(|c| c.set(previous));
    }
}

/// While the guard lives, the pipeline `apply_pipeline` runs is followed
/// by stages that read the sort key when `stages` do.
pub fn sort_key_read_after(stages: &[Bson]) -> SortKeyReadAfter {
    let reads = stages_read_sort_key(stages);
    SortKeyReadAfter(SORT_KEY_READ_AFTER.with(|c| c.replace(reads)))
}

/// Whether one of `stages` reads the sort key: `{$meta: "sortKey"}`, or a
/// window function that ranks.
fn stages_read_sort_key(stages: &[Bson]) -> bool {
    stages.iter().any(|st| {
        reads_sort_key(st)
            || st
                .as_document()
                .and_then(|d| {
                    d.get("$setWindowFields")
                        .or_else(|| d.get("$_internalSetWindowFields"))
                })
                .is_some_and(windowfields::reads_sort_key)
    })
}

/// Puts the previous downstream stages back when dropped.
pub struct Downstream(Vec<Bson>);

impl Drop for Downstream {
    fn drop(&mut self) {
        let previous = std::mem::take(&mut self.0);
        DOWNSTREAM.with(|d| *d.borrow_mut() = previous);
    }
}

/// While the guard lives, `stages` run after whatever pipeline
/// `apply_pipeline` runs: a stage's dependency analysis reads on into them.
pub fn downstream(stages: &[Bson]) -> Downstream {
    Downstream(DOWNSTREAM.with(|d| std::mem::replace(&mut *d.borrow_mut(), stages.to_vec())))
}

/// `$setWindowFields`, with the per-document stages right after it run on
/// each output document as it is made (mongod streams them; holding every
/// output first held every window's values at once -- RM-211). `at`: the
/// stage's place in `pipeline`. Returns the documents and how many of the
/// stages after it it ran.
#[allow(clippy::too_many_arguments)]
fn window_fields_streamed(
    spec: &Bson,
    docs: Vec<Document>,
    pipeline: &[Bson],
    at: usize,
    vars: &Vars,
    coll: Option<&Collation>,
    presorted: bool,
    sizes: Option<windowfields::Cached<'_>>,
    stores: Option<Vec<docstore::Stored>>,
) -> R<(Vec<Document>, usize, Option<Vec<docstore::Stored>>)> {
    let rest = &pipeline[at + 1..];
    let fused = rest
        .iter()
        .take_while(|s| {
            s.as_document()
                .filter(|d| d.len() == 1)
                .and_then(|d| d.keys().next())
                .is_some_and(|k| PER_DOCUMENT.contains(&k.as_str()))
        })
        .count();
    // The storages the window's documents kept, followed through the fused
    // stages when each is one whose effect on a storage is modelled and
    // none builds or holds a root (those read the whole input's keys,
    // `scanned_sort_keys`); the window hands them on in the order it took
    // them. A window's fused stage is this engine's streaming, not
    // mongod's: the storages go through it as they would stage by stage.
    let followed = stores.filter(|st| {
        st.len() == docs.len()
            && rest[..fused].iter().all(|stage| {
                stage
                    .as_document()
                    .and_then(|d| d.iter().next())
                    .is_some_and(|(n, sp)| {
                        is_modelled(n, sp) && !builds_new_root(n, sp) && !holds_root(n, sp)
                    })
            })
    });
    let mut next_store = followed.map(Vec::into_iter);
    let mut kept: Option<Vec<docstore::Stored>> = next_store.as_ref().map(|_| Vec::new());
    let mut after: Vec<Bson> = rest.to_vec();
    DOWNSTREAM.with(|d| after.extend(d.borrow().iter().cloned()));
    let fields = group::downstream_fields(&after);
    let mut out = Vec::new();
    let each = if presorted {
        windowfields::internal_set_window_fields_each
    } else {
        windowfields::set_window_fields_each
    };
    // What each stage read for each of its outputs, when a query-layer
    // sort that spilled feeds them (RM-326): the window's, then each fused
    // stage's, which counts the documents it was handed.
    let tracks = memlimit::tracks_reads(at);
    let mut window_reads = Vec::new();
    let mut fused_reads: Vec<(usize, Vec<usize>)> = vec![(0, Vec::new()); fused];
    // A rank refuses a document with no sort key as it reaches it (RM-522);
    // mongod's `$limit` behind it stops pulling first when it has its
    // documents, so the refusal is never reached.
    let wanted = docs
        .iter()
        .any(|d| d.contains_key(windowfields::NO_SORT_KEY_FIELD))
        .then(|| rest.get(fused).and_then(limit_of))
        .flatten();
    let mut enough = false;
    let ran = each(
        spec,
        docs,
        vars,
        fields.as_ref(),
        sizes,
        tracks.then_some(&mut window_reads),
        &mut |d| {
            let mut one = vec![d];
            let mut held: Option<Vec<docstore::Stored>> = next_store
                .as_mut()
                .map(|it| it.next().into_iter().collect());
            for (f, stage) in rest[..fused].iter().enumerate() {
                let (name, spec) = stage
                    .as_document()
                    .and_then(|s| s.iter().next())
                    .ok_or(Fallback::Defer)?;
                match held.take() {
                    Some(st) if st.len() == one.len() => {
                        let (o, k, _) = stored_stage(name, spec, one, st, vars, coll)?;
                        one = o;
                        held = Some(k);
                    }
                    _ => one = apply_stage(name, spec, one, vars, coll)?,
                }
                if tracks {
                    let (seen, reads) = &mut fused_reads[f];
                    *seen += 1;
                    if !one.is_empty() {
                        reads.push(*seen);
                    }
                }
                if one.is_empty() {
                    break;
                }
            }
            match (kept.as_mut(), held) {
                (Some(k), Some(h)) if h.len() == one.len() => k.extend(h),
                _ => kept = None,
            }
            out.extend(one);
            if wanted.is_some_and(|n| out.len() >= n) {
                enough = true;
                // Stops the stage; not an error (below).
                return Err(Fallback::Defer);
            }
            Ok(())
        },
    );
    match ran {
        Err(_) if enough => {}
        other => other?,
    }
    if tracks {
        memlimit::note_stage_reads(at, window_reads);
        for (f, (_, reads)) in fused_reads.into_iter().enumerate() {
            memlimit::note_stage_reads(at + 1 + f, reads);
        }
    }
    let kept = kept.filter(|k| k.len() == out.len());
    Ok((out, fused, kept))
}

/// `$facet` — run each named sub-pipeline over a copy of the same input docs and
/// collect the results into one output doc. Defers if any sub-pipeline defers.
/// `$redact` — content-based, recursive document / sub-document pruning. The
/// expression is evaluated against each (sub-)document and must return one of the
/// sentinels `$$KEEP` (include as-is, no recursion), `$$PRUNE` (drop it), or
/// `$$DESCEND` (recurse into nested docs / arrays-of-docs). Mirrors
/// `aggregate._stage_redact`; a missing/empty expression or a non-sentinel result
/// defers (Python raises).
fn redact_stage(spec: &Bson, docs: Vec<Document>, vars: &Vars) -> R<Vec<Document>> {
    // No empty-spec special case: mongod evaluates `{}` (and `null`) like any
    // other expression and reports the RESULT as a non-sentinel, not the spec
    // as missing. Probed on 8.2.11.
    let vars = redact_vars(vars);
    let mut out = Vec::with_capacity(docs.len());
    for doc in docs {
        if let Some(r) = redact_subdoc(&doc, spec, &vars)? {
            out.push(r);
        }
    }
    Ok(out)
}

/// `$redact`'s decision markers, bound only for the duration of its own
/// evaluation — which is what mongod does. Outside `$redact` these names are
/// undefined variables (17276), so they cannot leak into user output, and the
/// stage dispatches on the marker rather than on the string `"$$KEEP"`, so a
/// stored string can no longer impersonate a decision.
///
/// Comparison is by VALUE here (vars live in a BSON document), where the Python
/// port compares by identity. The payloads are deliberately distinctive, so a
/// stored Binary is the only collision — the same assumption mongod makes about
/// its internal constants. Keep the payloads identical across the two ports.
fn redact_marker(name: &str) -> Bson {
    Bson::Binary(bson::Binary {
        subtype: bson::spec::BinarySubtype::UserDefined(0x80),
        bytes: format!("$redact.{name}").into_bytes(),
    })
}

fn redact_vars(vars: &Vars) -> Vars {
    let mut v = vars.clone();
    for name in ["KEEP", "PRUNE", "DESCEND"] {
        v.insert(name, redact_marker(name));
    }
    v
}

/// The decision a `$redact` expression produced, or the offending value.
enum Decision {
    Keep,
    Prune,
    Descend,
    Other(Bson),
}

fn redact_decide(doc: &Document, spec: &Bson, vars: &Vars) -> R<Decision> {
    let v = evaluate(spec, doc, vars)?;
    Ok(if v == redact_marker("KEEP") {
        Decision::Keep
    } else if v == redact_marker("PRUNE") {
        Decision::Prune
    } else if v == redact_marker("DESCEND") {
        Decision::Descend
    } else {
        Decision::Other(v)
    })
}

fn redact_subdoc(doc: &Document, spec: &Bson, vars: &Vars) -> R<Option<Document>> {
    match redact_decide(doc, spec, vars)? {
        Decision::Keep => Ok(Some(doc.clone())),
        Decision::Prune => Ok(None),
        Decision::Descend => Ok(Some(redact_descend(doc, spec, vars)?)),
        // Nameable at the command layer as mongod's 17053 — see
        // [`redact_runtime_error`], which recovers the offending value.
        Decision::Other(_) => Err(Fallback::Defer),
    }
}

fn redact_descend(doc: &Document, spec: &Bson, vars: &Vars) -> R<Document> {
    let mut out = Document::new();
    for (k, v) in doc {
        match v {
            Bson::Document(sub) => {
                if let Some(r) = redact_subdoc(sub, spec, vars)? {
                    out.insert(k, r);
                }
            }
            Bson::Array(arr) => {
                out.insert(k, Bson::Array(redact_list(arr, spec, vars)?));
            }
            other => {
                out.insert(k, other.clone());
            }
        }
    }
    Ok(out)
}

/// Redact one array, recursing into NESTED arrays as mongod does.
///
/// This walked only the top level, so a sub-document one array deeper —
/// `[[{lvl: 9}]]` — was passed through untouched and returned to the caller.
/// mongod prunes it and leaves the inner array in place (`[[]]`).
fn redact_list(values: &[Bson], spec: &Bson, vars: &Vars) -> R<Vec<Bson>> {
    let mut out = Vec::with_capacity(values.len());
    for elem in values {
        match elem {
            Bson::Document(sub) => {
                if let Some(r) = redact_subdoc(sub, spec, vars)? {
                    out.push(Bson::Document(r));
                }
            }
            Bson::Array(inner) => out.push(Bson::Array(redact_list(inner, spec, vars)?)),
            other => out.push(other.clone()),
        }
    }
    Ok(out)
}

/// mongod's `Value::toString` — the rendering `$redact`'s 17053 uses.
///
/// NOT the shell form `argtypes::render_stage_value` produces: no inner spaces
/// in containers (`{k: 1}` / `[1, "a"]`), an ObjectId bare rather than
/// `ObjectId('…')`, and a date as ISO-8601 rather than `new Date(<ms>)`. Two
/// renderers, both mongod's, used by different messages — probed on 8.2.11.
pub fn render_value_compact(v: &Bson) -> String {
    // A string that is not UTF-8 prints escaped (`bsondoc::escape_key`); a
    // reply's error message carries those bytes back out, as mongod quotes
    // them (RM-222).
    if let Some(b) = crate::bsondoc::as_invalid_utf8(v) {
        return format!("\"{}\"", crate::bsondoc::message_escape(b));
    }
    match v {
        Bson::Null => "null".to_string(),
        Bson::Boolean(b) => b.to_string(),
        Bson::String(s) => format!("\"{s}\""),
        Bson::Int32(n) => n.to_string(),
        Bson::Int64(n) => n.to_string(),
        // C's `%g`, precision 6 -- mongod's VALUE rendering. The `as i64` cast
        // that stood here lost the sign of `-0.0` and saturated for anything
        // past `i64::MAX`, so `1e308` printed `9223372036854775807`.
        Bson::Double(d) => crate::format_double_g(*d),
        Bson::Decimal128(d) => d.to_string(),
        Bson::ObjectId(oid) => oid.to_hex(),
        // mongod always renders exactly three fractional digits and a `Z`.
        // RFC-3339 formatting omits the fraction when it is zero, which showed
        // up as `2026-01-02T03:04:05Z` against mongod's `...05.000Z`.
        Bson::DateTime(d) => {
            let ms = d.timestamp_millis();
            let secs = ms.div_euclid(1000);
            let frac = ms.rem_euclid(1000);
            match bson::DateTime::from_millis(secs * 1000).try_to_rfc3339_string() {
                Ok(base) => {
                    let stem = base
                        .split_once('.')
                        .map(|(head, _)| head.to_string())
                        .unwrap_or_else(|| base.trim_end_matches('Z').replace("+00:00", ""));
                    format!("{stem}.{frac:03}Z")
                }
                Err(_) => format!("{d:?}"),
            }
        }
        Bson::Array(a) => format!(
            "[{}]",
            a.iter()
                .map(render_value_compact)
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Bson::Document(d) => format!(
            "{{{}}}",
            d.iter()
                .map(|(k, v)| format!("{k}: {}", render_value_compact(v)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        // Same trap as `render_stage_value`: the catch-all was Rust's `Debug`,
        // so `$redact` returning a regex reported
        // `Regex { pattern: "a", options: "" }` where mongod says `/a/`.
        //
        // This is mongod's THIRD value rendering, not a duplicate of
        // `render_stage_value`: the 40228 / 17053 family QUOTES binary
        // (`BinData(0, "7A")` against `$limit`'s `BinData(0, 7A)`) and wraps
        // code as `Code("x=1")` where the other renders the code text bare.
        // Probed side by side on 8.2.11 (2026-09-02).
        Bson::RegularExpression(r) => format!("/{}/{}", r.pattern, r.options),
        Bson::Binary(b) => format!(
            "BinData({}, \"{}\")",
            u8::from(b.subtype),
            b.bytes
                .iter()
                .map(|byte| format!("{byte:02X}"))
                .collect::<String>()
        ),
        Bson::Timestamp(t) => format!("Timestamp({}, {})", t.time, t.increment),
        Bson::JavaScriptCode(c) => format!("Code(\"{c}\")"),
        Bson::JavaScriptCodeWithScope(c) => format!("Code(\"{}\")", c.code),
        Bson::Symbol(sym) => format!("\"{sym}\""),
        Bson::MinKey => "MinKey".to_string(),
        Bson::MaxKey => "MaxKey".to_string(),
        // mongod 8.2.11's `Value` rendering (RM-622).
        Bson::Undefined => "undefined".to_string(),
        other => format!("{other:?}"),
    }
}

/// Name a `$redact` failure that the engine could only signal as `Fallback`.
///
/// The `update::arith_type_error` template: a standalone validator that names
/// the errors it *can* name, leaving `Fallback` for genuinely unimplemented
/// constructs. It exists because `Fallback` is a unit struct carrying no code —
/// widening it would touch 34 construction sites in this file plus the PyO3
/// boundary, and on the Python server `Fallback` legitimately means "the pure
/// engine runs instead". On a server with no Python it became a generic
/// `BadValue`, which is what `$redact`'s 17053 surfaced as.
///
/// Re-runs the stages preceding each `$redact` so the decision is evaluated
/// against the documents that stage would actually have seen, then returns
/// mongod's `(code, errmsg)` for the first non-sentinel result.
pub fn redact_runtime_error(
    docs: &[Document],
    stages: &[Bson],
    vars: &Vars,
    collation: Option<&Collation>,
) -> Option<(i32, String)> {
    for (i, stage) in stages.iter().enumerate() {
        let Bson::Document(d) = stage else { continue };
        let Some(spec) = d.get("$redact") else {
            continue;
        };
        let input = apply_pipeline(copied(docs).ok()?, &stages[..i], vars, collation).ok()?;
        let rvars = redact_vars(vars);
        for doc in &input {
            if let Ok(Decision::Other(v)) = redact_decide(doc, spec, &rvars) {
                return Some((
                    17053,
                    format!(
                        "$redact's expression should not return anything aside from the \
                         variables $$KEEP, $$DESCEND, and $$PRUNE, but returned {}",
                        render_value_compact(&v)
                    ),
                ));
            }
        }
    }
    None
}

/// Whether `runtime_error` could possibly name a failure in this pipeline.
///
/// The caller must CLONE the input documents to keep them for the naming
/// re-check, and that clone happens on the SUCCESS path too — so the gate has
/// to stay narrow. `$redact` and `$densify` are rare enough to gate on the
/// stage alone, but `$project` / `$addFields` / `$set` are ubiquitous, and
/// gating on those would copy every input document for the majority of
/// aggregations. So the scan looks for the specific shape that can fail: a
/// `$switch` with no `default`, and a `$bucket` with no `default`.
///
/// This walks the pipeline SPEC, never the documents, so it is proportional to
/// the query rather than to the data.
pub fn may_name_runtime_error(stages: &[Bson]) -> bool {
    fn has_defaultless_switch(expr: &Bson) -> bool {
        match expr {
            Bson::Document(d) => {
                if let Some(Bson::Document(sw)) = d.get("$switch") {
                    if sw.get("default").is_none() {
                        return true;
                    }
                }
                d.values().any(has_defaultless_switch)
            }
            Bson::Array(a) => a.iter().any(has_defaultless_switch),
            _ => false,
        }
    }
    /// A numeric-guard operator anywhere in the stage: its operand type is only
    /// known at evaluation, so naming its 28765 needs the input documents.
    fn has_numeric_guard(expr: &Bson) -> bool {
        match expr {
            Bson::Document(d) => d.iter().any(|(k, v)| {
                // `(A && B) || (A && C)` factored to `A && (B || C)`: identical,
                // and it keeps the cheap table lookup ahead of the recursive
                // call, which clippy's own suggested rewrite would have
                // reversed. Unfactored this trips `clippy::nonminimal_bool`,
                // which CI runs as `-D warnings` -- green today only because
                // the workflows take an unpinned `stable` toolchain whose
                // clippy is older than 0.1.96.
                k != "$literal"
                    && (NUMERIC_GUARD.iter().any(|(n, _)| n == k) || has_numeric_guard(v))
            }),
            Bson::Array(a) => a.iter().any(has_numeric_guard),
            _ => false,
        }
    }
    stages.iter().any(|stage| {
        let Bson::Document(d) = stage else {
            return false;
        };
        if d.contains_key("$redact") || d.contains_key("$densify") {
            return true;
        }
        if d.values().any(has_numeric_guard) {
            return true;
        }
        if let Some(Bson::Document(b)) = d.get("$bucket") {
            if matches!(b.get("default"), None | Some(Bson::Null)) {
                return true;
            }
        }
        ["$project", "$addFields", "$set"]
            .iter()
            .filter_map(|k| d.get(*k))
            .any(has_defaultless_switch)
    })
}

/// Name a RUNTIME aggregation failure that the engine can only signal as
/// `Fallback`, so the Rust server can answer mongod's code instead of a
/// generic `2 BadValue`.
///
/// Runtime = discoverable only while processing documents, so no spec-level
/// check at the command layer can reach it. `redact_runtime_error` was the
/// first of these; the pattern is deliberately a STANDALONE re-check rather
/// than a payload on `Fallback`, which is a unit struct returned from ~37
/// sites and carries the "defer to Python" contract the parity suites pin.
///
/// Each namer must be certain of its own cause: it re-runs the prefix pipeline
/// and reproduces only the specific condition it names, so a pipeline that
/// defers for some OTHER reason still falls through to the generic message.
/// Caveat: when one pipeline contains two runtime faults, the code named here
/// is the first this function finds, which need not be the one mongod would
/// report first. Every message below was probed against mongod 8.2.11
/// (2026-08-31).
/// The unary operators mongod guards with `$OP only supports numeric types,
/// not <type>`, and the code each uses. Derived from mongod 8.2.11 -- `$round`
/// and `$trunc` answer 51081 where the rest answer 28765.
const NUMERIC_GUARD: &[(&str, i32)] = &[
    ("$abs", 28765),
    ("$acos", 28765),
    ("$acosh", 28765),
    ("$asin", 28765),
    ("$asinh", 28765),
    ("$atan", 28765),
    ("$atanh", 28765),
    ("$bitNot", 28765),
    ("$ceil", 28765),
    ("$cos", 28765),
    ("$cosh", 28765),
    ("$degreesToRadians", 28765),
    ("$exp", 28765),
    ("$floor", 28765),
    ("$ln", 28765),
    ("$log10", 28765),
    ("$radiansToDegrees", 28765),
    ("$round", 51081),
    ("$sin", 28765),
    ("$sinh", 28765),
    ("$sqrt", 28765),
    ("$tan", 28765),
    ("$tanh", 28765),
    ("$trunc", 51081),
];

/// Whether mongod can FOLD this expression at optimization time.
///
/// Decides which prefix an error carries: a folded expression fails under
/// `Failed to optimize pipeline :: caused by ::`, a document-dependent one
/// under `Executor error during aggregate command on namespace: …`. Probed on
/// 8.2.11 -- a field path, `$$ROOT` / `$$CURRENT`, a variable bound from the
/// input and `$rand` are execution-time; literals, `$$NOW` and the command's
/// own `let` values fold. Mirrors `expressions.is_constant_expression`.
///
/// CONSERVATIVE: anything unrecognised is treated as non-constant, which keeps
/// the executor prefix that was there before.
pub fn is_constant_expression(expr: &Bson, bound: &[String]) -> bool {
    match expr {
        Bson::String(s) => {
            if let Some(var) = s.strip_prefix("$$") {
                let base = var.split('.').next().unwrap_or(var);
                return base == "NOW" || base == "CLUSTER_TIME" || bound.iter().any(|b| b == base);
            }
            !s.starts_with('$') // a bare `$path` reads the document
        }
        Bson::Array(a) => a.iter().all(|e| is_constant_expression(e, bound)),
        Bson::Document(d) => d.iter().all(|(op, arg)| {
            if op == "$literal" {
                return true;
            }
            // `$rand` is non-deterministic; the binding operators take their
            // variable from the input, so `$map` over a literal still does not
            // fold (probed). `$getField` never folds either -- not even with a
            // wholly literal `input` (`{$getField: {field: 0, input: {a: 1}}}`
            // is an EXECUTOR error on 8.2.11, probed 2026-09-02). Nor do the
            // `$similarity*` expressions 8.2 added: two literal vectors of
            // different sizes are an executor error (probed 2026-10-20). Nor
            // `$zip`, `$setField` or `$unsetField`: a literal input of the
            // wrong type is an executor error too (probed 2026-10-22). Nor the
            // regex operators or `$sortArray`, whose literal input of the wrong
            // type fails per document, in SBE with SBE's code (2026-10-23).
            // Nor `$meta`, which reads each document's metadata: a `$match`
            // reading a missing sort key is an executor error (8.2.11,
            // RM-633).
            if matches!(
                op.as_str(),
                "$rand"
                    | "$meta"
                    | "$map"
                    | "$filter"
                    | "$reduce"
                    | "$getField"
                    | "$zip"
                    | "$setField"
                    | "$unsetField"
                    | "$similarityCosine"
                    | "$similarityDotProduct"
                    | "$similarityEuclidean"
                    | "$regexFind"
                    | "$regexFindAll"
                    | "$regexMatch"
                    | "$sortArray"
            ) {
                return false;
            }
            if op == "$let" {
                let Bson::Document(l) = arg else { return false };
                let Some(Bson::Document(vars)) = l.get("vars") else {
                    return false;
                };
                if !vars.iter().all(|(_, v)| is_constant_expression(v, bound)) {
                    return false;
                }
                let mut inner = bound.to_vec();
                inner.extend(vars.keys().cloned());
                return l
                    .get("in")
                    .map(|e| is_constant_expression(e, &inner))
                    .unwrap_or(false);
            }
            is_constant_expression(arg, bound)
        }),
        _ => true,
    }
}

/// Report mongod's numeric type guard for an operand the engine deferred.
///
/// The operators know the operand's type when they evaluate it, but their only
/// failure signal is `Fallback`, which carries no code -- so on a server with no
/// Python every one of these answered a generic `BadValue`. This re-evaluates
/// just the ARGUMENT (not the operator) against the documents the stage sees,
/// which is enough to name the error. The `update::arith_type_error` template,
/// like the rest of this module's validators.
///
/// A null operand is not an error (mongod returns null), and `Decimal128` IS
/// numeric -- it is deferred for a different reason, so reporting a type guard
/// for it would be wrong.
fn numeric_guard_error(
    docs: &[Document],
    stages: &[Bson],
    vars: &Vars,
    collation: Option<&Collation>,
) -> Option<(i32, String, bool)> {
    for (i, stage) in stages.iter().enumerate() {
        let Bson::Document(d) = stage else { continue };
        let mut found: Option<(String, i32, Bson)> = None;
        for (_, spec) in d {
            collect_numeric_guard(spec, &mut found);
        }
        let Some((op, code, arg)) = found else {
            continue;
        };
        let input = apply_pipeline(copied(docs).ok()?, &stages[..i], vars, collation).ok()?;
        for doc in &input {
            let Ok(v) = expressions::evaluate(doc, &arg, vars) else {
                continue;
            };
            if matches!(
                v,
                Bson::Null
                    | Bson::Undefined
                    | Bson::Int32(_)
                    | Bson::Int64(_)
                    | Bson::Double(_)
                    | Bson::Decimal128(_)
            ) {
                continue;
            }
            // The wrapper follows the ARGUMENT: a constant one folds.
            let constant = is_constant_expression(&arg, &vars.keys().cloned().collect::<Vec<_>>());
            return Some((
                code,
                format!(
                    "{op} only supports numeric types, not {}",
                    crate::query::bson_type_name(&v)
                ),
                constant,
            ));
        }
    }
    None
}

/// Find the first numeric-guard operator inside a stage spec, with its argument.
fn collect_numeric_guard(expr: &Bson, found: &mut Option<(String, i32, Bson)>) {
    if found.is_some() {
        return;
    }
    match expr {
        Bson::Array(items) => items.iter().for_each(|i| collect_numeric_guard(i, found)),
        Bson::Document(d) => {
            for (k, v) in d {
                if k == "$literal" {
                    continue;
                }
                if let Some((_, code)) = NUMERIC_GUARD.iter().find(|(n, _)| n == k) {
                    // A one-element list is the single argument (`apply_op`
                    // unwraps it). For `$round` / `$trunc` the list is
                    // `[input, place]` and the numeric guard is about the
                    // INPUT: taking the whole array named its type as "array",
                    // where mongod names the input's ("string" for
                    // `{$round: ["abc", 1]}`).
                    let arg = match v {
                        Bson::Array(a) if !a.is_empty() => a[0].clone(),
                        other => other.clone(),
                    };
                    *found = Some((k.clone(), *code, arg));
                    return;
                }
                collect_numeric_guard(v, found);
            }
        }
        _ => {}
    }
}

pub fn runtime_error(
    docs: &[Document],
    stages: &[Bson],
    vars: &Vars,
    collation: Option<&Collation>,
) -> Option<(i32, String, bool)> {
    if let Some((code, msg)) = redact_runtime_error(docs, stages, vars, collation) {
        // Not folded: `$redact` reads the document by definition.
        return Some((code, msg, false));
    }
    if let Some(found) = numeric_guard_error(docs, stages, vars, collation) {
        return Some(found);
    }
    // mongod's wording for a `$switch` with no matching branch and no default.
    // `$bucket` is implemented over `$switch` inside mongod, so it reports the
    // SAME sentence.
    const NO_BRANCH: &str = concat!(
        "$switch could not find a matching branch for an input, ",
        "and no default was specified."
    );
    for (i, stage) in stages.iter().enumerate() {
        let Bson::Document(d) = stage else { continue };
        if let Some(spec) = d.get("$densify") {
            let input = apply_pipeline(copied(docs).ok()?, &stages[..i], vars, collation).ok()?;
            if densify_field_type_fault(spec, &input) {
                return Some((
                    5733201,
                    "Densify field type must be numeric or a date".to_string(),
                    false,
                ));
            }
        }
        if let Some(spec) = d.get("$bucket") {
            let input = apply_pipeline(copied(docs).ok()?, &stages[..i], vars, collation).ok()?;
            if bucket_unmatched_fault(spec, &input, vars) {
                let code = crate::expressions::no_branch_code();
                return Some((code, NO_BRANCH.to_string(), false));
            }
        }
        for key in ["$project", "$addFields", "$set"] {
            let Some(spec) = d.get(key) else { continue };
            let input = apply_pipeline(copied(docs).ok()?, &stages[..i], vars, collation).ok()?;
            if switch_unmatched_fault(spec, &input, vars) {
                return Some((40066, NO_BRANCH.to_string(), false));
            }
        }
    }
    None
}

/// True when some document's densify field holds a value that is neither
/// numeric nor a date. Only that cause -- a malformed `range` defers instead,
/// and is reported by the command layer's spec validation.
fn densify_field_type_fault(spec: &Bson, docs: &[Document]) -> bool {
    let Bson::Document(s) = spec else {
        return false;
    };
    let Some(Bson::String(field)) = s.get("field") else {
        return false;
    };
    docs.iter().any(|d| match paths::get_path(d, field) {
        Some(v) => {
            !matches!(
                v,
                Bson::Int32(_) | Bson::Int64(_) | Bson::Double(_) | Bson::Decimal128(_)
            ) && !matches!(v, Bson::DateTime(_))
        }
        None => false,
    })
}

/// True when `$bucket` has no usable `default` and some document's `groupBy`
/// value falls outside every bucket -- the arm `bucket_stage` gives up on.
fn bucket_unmatched_fault(spec: &Bson, docs: &[Document], vars: &Vars) -> bool {
    let Bson::Document(s) = spec else {
        return false;
    };
    // An explicit null `default` is a default, as it is in `bucket_stage`.
    if s.get("default").is_some() {
        return false;
    }
    let (Some(group_by), Some(Bson::Array(boundaries))) = (s.get("groupBy"), s.get("boundaries"))
    else {
        return false;
    };
    if boundaries.len() < 2 {
        return false;
    }
    docs.iter().any(|d| {
        let Ok(v) = expressions::evaluate(d, group_by, vars) else {
            return false;
        };
        !(0..boundaries.len() - 1).any(|i| {
            matches!(
                expressions::py_order(&boundaries[i], &v),
                Ok(Some(Ordering::Less | Ordering::Equal))
            ) && matches!(
                expressions::py_order(&v, &boundaries[i + 1]),
                Ok(Some(Ordering::Less))
            )
        })
    })
}

/// True when a `$switch` anywhere in a projection-style spec matches no branch
/// for some document and declares no `default`.
fn switch_unmatched_fault(spec: &Bson, docs: &[Document], vars: &Vars) -> bool {
    fn walk(expr: &Bson, doc: &Document, vars: &Vars) -> bool {
        match expr {
            Bson::Document(d) => {
                if let Some(Bson::Document(sw)) = d.get("$switch") {
                    if sw.get("default").is_none() {
                        if let Some(Bson::Array(branches)) = sw.get("branches") {
                            let matched = branches.iter().any(|b| match b {
                                Bson::Document(bd) => bd
                                    .get("case")
                                    .and_then(|c| expressions::evaluate(doc, c, vars).ok())
                                    .is_some_and(|v| expressions::truthy(&v)),
                                _ => false,
                            });
                            if !matched {
                                return true;
                            }
                        }
                    }
                }
                d.values().any(|v| walk(v, doc, vars))
            }
            Bson::Array(a) => a.iter().any(|v| walk(v, doc, vars)),
            _ => false,
        }
    }
    docs.iter().any(|d| walk(spec, d, vars))
}

fn facet_stage(
    spec: &Bson,
    mut docs: Vec<Document>,
    vars: &Vars,
    coll: Option<&Collation>,
) -> R<Vec<Document>> {
    let Bson::Document(s) = spec else {
        return Err(Fallback::Defer);
    };
    if s.is_empty() {
        return Err(Fallback::Defer); // Python raises 40169 (must be a non-empty object)
    }
    let n = s.len();
    let ahead = FACET_AHEAD.with(|a| a.borrow().clone());
    let mut out = Document::new();
    // The output document's size so far (RM-211).
    let mut used = 0usize;
    for (i, (name, sub)) in s.iter().enumerate() {
        let Bson::Array(sub_pipeline) = sub else {
            return Err(Fallback::Defer); // Python raises 40170 (entry must be an array)
        };
        // Each stage must be a non-empty object and not a nested $facet — else
        // defer so Python raises 40171 / 40600.
        for stage in sub_pipeline {
            match stage {
                Bson::Document(d) if !d.is_empty() && !d.contains_key("$facet") => {}
                _ => return Err(Fallback::Defer),
            }
        }
        // The last sub-pipeline can consume the input docs directly; earlier
        // ones each need their own copy.
        let input = if i + 1 == n {
            std::mem::take(&mut docs)
        } else {
            copied(&docs)?
        };
        // Each facet runs behind the stages ahead of the `$facet`: a
        // `$sort` in it after a `$group` sizes the group as SBE built it,
        // as it would with no `$facet` (measured 8.2.11, RM-1080).
        FACET_AHEAD.with(|a| a.borrow_mut().clone_from(&ahead));
        let before = crate::memlimit::sorted_so_far();
        let mut result = apply_pipeline(input, sub_pipeline, vars, coll)?;
        drop_metadata(&mut result);
        // mongod counts the last of two or more facets' sorts twice
        // (measured 8.2.11, RM-1086).
        if n > 1 && i + 1 == n {
            crate::memlimit::count_sorted_since_again(before);
        }
        for d in &result {
            crate::memlimit::facet_add(&mut used, d)?;
        }
        out.insert(
            name.clone(),
            Bson::Array(result.into_iter().map(Bson::Document).collect()),
        );
    }
    Ok(vec![out])
}

// --- $sort (mirrors storage.sort_docs / _SortKey) -----------------------

/// `(path, reverse)` pairs from a sort spec. Each direction must be `1`/`-1`
/// (ints or bools coerced as Python's `int(d)`); anything else (textScore meta,
/// floats, ...) defers.
pub fn sort_fields(spec: &Bson) -> R<Vec<(String, bool)>> {
    let Bson::Document(d) = spec else {
        return Err(Fallback::Defer);
    };
    if d.is_empty() {
        return Err(Fallback::Defer); // Python raises 15976 (must have at least one key)
    }
    let mut out = Vec::with_capacity(d.len());
    for (field, dir) in d {
        // mongod accepts int/long ±1 or a whole double ±1.0. A bool is "Illegal
        // key" (15974), not 1/-1 (so don't let as_int_like coerce true -> 1); a
        // numeric non-±1 defers so Python raises 15975; non-numeric -> 15974.
        let n = match dir {
            Bson::Boolean(_) => None,
            Bson::Int32(_) | Bson::Int64(_) => as_int_like(dir),
            Bson::Double(f) if f.fract() == 0.0 => Some(*f as i128),
            _ => None,
        };
        match n {
            Some(1) => out.push((field.clone(), false)),
            Some(-1) => out.push((field.clone(), true)),
            _ => return Err(Fallback::Defer),
        }
    }
    Ok(out)
}

/// The values a `$sort` on `fields` compares for `d`, one per field.
pub fn sort_key_values(d: &Document, fields: &[(String, bool)]) -> R<Vec<Bson>> {
    // A sort on `_id` alone compares the whole value, an array as an array
    // (after documents), where any other sort takes an array's smallest
    // element: mongod 8.2.11 sorts a `$group`'s array keys `b, z, {x: 1},
    // [], [5], [x, q]` by `{_id: 1}` and `[], [5], b, [x, q], z, {x: 1}` by
    // `{t: 1}` or `{_id: 1, n: 1}` (measured 2026-10-27, RM-329).
    if let [(path, _)] = fields {
        if path == "_id" {
            let v = d.get("_id").cloned().unwrap_or(Bson::Null);
            if !order::is_sortable(&v) {
                return Err(Fallback::Defer);
            }
            return Ok(vec![v]);
        }
    }
    // mongod refuses a document whose sort paths meet two different arrays,
    // or name an array index that an element also carries as a key -- per
    // document, at execution time, so it belongs under the executor wrapper.
    let refusal_paths: Vec<&str> = fields.iter().map(|(p, _)| p.as_str()).collect();
    if let Some(refusal) = crate::array_keys::refusal(d, &refusal_paths) {
        let (code, message) = crate::index_keys::sort_refusal(&refusal);
        return Err(Fallback::mongo(code, message).with_folded(false));
    }
    let mut keys = Vec::with_capacity(fields.len());
    for (path, rev) in fields {
        // `sort_path_values` walks THROUGH arrays the way mongod's sort-key
        // generation does; `get_path` reads a numeric component only as an
        // index and never descends, which ranked `x: [{y: 1}]` with the
        // documents that have no `x.y` at all.
        let resolved = paths::sort_path_values(d, path);
        let mut best: Option<Bson> = None;
        for (v, indexed) in resolved {
            if !order::is_sortable(v) {
                return Err(Fallback::Defer);
            }
            // An array reached by an explicit INDEX is the sort value as it
            // stands; one reached by a field name is descended a level.
            let rep = if indexed {
                v.clone()
            } else {
                order::array_sort_value(v.clone(), *rev).ok_or(Fallback::Defer)?
            };
            best = Some(match best {
                None => rep,
                Some(cur) => {
                    let c = order::cmp(&rep, &cur);
                    let take = if *rev {
                        c == Ordering::Greater
                    } else {
                        c == Ordering::Less
                    };
                    if take {
                        rep
                    } else {
                        cur
                    }
                }
            });
        }
        // A path that resolves nowhere ranks with null, as `get_path` did.
        keys.push(best.unwrap_or(Bson::Null));
    }
    Ok(keys)
}

/// `{$_secantusSortKey: {into, by, partitionBy?}}`: an internal stage the
/// command layer puts after a `$sort` whose sort key a later stage reads (a
/// `{$meta: "sortKey"}`, a `$_internalSetWindowFields`'s ranks). It writes
/// the sort key mongod keeps as metadata, an array with one value per sort
/// field, under `into`: a missing value is null and an empty array
/// `undefined`, which `$rank` tells apart and pymongo decodes as `None`
/// (`$type` shows it; measured 8.2.11, 2026-11-10).
///
/// In front of a `$setWindowFields` it writes the key of the `$sort` mongod
/// runs that stage behind: a computed `partitionBy`, which mongod sorts on
/// as a field it sets first, and then `by`, the partition's path and the
/// `sortBy` (RM-520).
fn sort_key_stage(docs: Vec<Document>, spec: &Bson, vars: &Vars) -> R<Vec<Document>> {
    /// Where a computed partition is held while its key is taken.
    const PARTITION: &str = "__secantus_meta_partitionKey";
    let spec = spec.as_document().ok_or(Fallback::Defer)?;
    let Some(Bson::String(into)) = spec.get("into") else {
        return Err(Fallback::Defer);
    };
    let partition = spec.get("partitionBy");
    let mut fields = match spec.get("by") {
        Some(by) => sort_fields(by)?,
        None if partition.is_some() => Vec::new(),
        None => return Err(Fallback::Defer),
    };
    if partition.is_some() {
        fields.insert(0, (PARTITION.to_string(), false));
    }
    docs.into_iter()
        .map(|mut d| {
            if let Some(by) = partition {
                match evaluate(by, &d, vars)? {
                    Bson::Undefined => None,
                    v => d.insert(PARTITION, v),
                };
            }
            let keys = sort_key_values(&d, &fields);
            if partition.is_some() {
                d.remove(PARTITION);
            }
            d.insert(into.clone(), Bson::Array(keys?));
            Ok(d)
        })
        .collect()
}

fn stage_name_of(stage: &Bson) -> &str {
    stage
        .as_document()
        .and_then(|d| d.keys().next())
        .map_or("", String::as_str)
}

/// mongod's `canSwapWithSkippingOrLimitingStage`: a stage that hands on
/// each document it is given, one for one. A `$lookup` / `$graphLookup`
/// that takes in the `$unwind` after it does not.
pub fn swaps_with_skip_and_limit(stage: &Bson, next: Option<&Bson>) -> bool {
    // A stage the command layer wrapped to carry the score metadata past it
    // is the stage it wraps; one that sets that metadata hands each
    // document on.
    if let Some(inner) = stage
        .as_document()
        .and_then(|d| d.get_document("$_secantusCarry").ok())
        .and_then(|c| c.get_document("stage").ok())
    {
        return matches!(
            inner.keys().next().map(String::as_str),
            Some("$replaceRoot" | "$replaceWith")
        );
    }
    match stage_name_of(stage) {
        "$_secantusSetMetadata" => true,
        "$project"
        | "$addFields"
        | "$set"
        | "$unset"
        | "$replaceRoot"
        | "$replaceWith"
        | crate::sbe::ENGINE_STAGE => true,
        name @ ("$lookup" | "$graphLookup") => {
            let as_field = stage
                .as_document()
                .and_then(|d| d.get_document(name).ok())
                .and_then(|spec| spec.get_str("as").ok());
            let unwound = next
                .and_then(Bson::as_document)
                .and_then(|d| match d.get("$unwind") {
                    Some(Bson::String(path)) => Some(path.clone()),
                    Some(Bson::Document(spec)) => spec.get_str("path").ok().map(str::to_string),
                    _ => None,
                });
            !matches!((as_field, unwound), (Some(a), Some(u)) if u == format!("${a}"))
        }
        _ => false,
    }
}

/// The limit a `$sort` takes from the stages `after` it
/// (`DocumentSource::extractLimitForPushdown`, mongod 8.2): the least
/// `$limit`, each plus the `$skip`s before it, that only `$skip`s, other
/// `$limit`s and stages passing each document on stand before (RM-399:
/// `[$sort, $addFields, {$limit: 50}]` sorts as a top 50). A `$limit`
/// behind an `$unwind` that keeps every document counts too, as mongod
/// copies it ahead of the `$unwind` ([`limit_behind`], RM-903).
pub fn limit_for_pushdown(after: &[Bson]) -> Option<usize> {
    let (mut skip, mut limit) = (0usize, None::<usize>);
    for (i, stage) in after.iter().enumerate() {
        if let Some(k) = paging_count(stage, "$skip") {
            skip = skip.saturating_add(k);
        } else if let Some(k) = paging_count(stage, "$limit") {
            let k = k.saturating_add(skip);
            limit = Some(limit.map_or(k, |l| l.min(k)));
        } else if unwind_keeps_all(stage) {
            // One the join before it absorbed never gets here: that join
            // does not swap.
            if let Some(k) = limit_behind(&after[i + 1..]) {
                let k = k.saturating_add(skip);
                limit = Some(limit.map_or(k, |l| l.min(k)));
            }
            break;
        } else if !swaps_with_skip_and_limit(stage, after.get(i + 1)) {
            break;
        }
    }
    limit
}

/// The amount of a `$skip` or `$limit` stage, whichever `name` is.
/// The count of a `{$skip: n}` or `{$limit: n}` stage, as `name` asks.
pub fn paging_count(stage: &Bson, name: &str) -> Option<usize> {
    stage
        .as_document()
        .and_then(|d| d.get(name))
        .and_then(as_int_like)
        .and_then(|n| usize::try_from(n).ok())
}

/// Whether `stage` is an `$unwind` with `preserveNullAndEmptyArrays`, which
/// hands on at least one document for each it reads.
pub fn unwind_keeps_all(stage: &Bson) -> bool {
    stage
        .as_document()
        .and_then(|d| d.get_document("$unwind").ok())
        .and_then(|u| u.get_bool("preserveNullAndEmptyArrays").ok())
        .unwrap_or(false)
}

/// The `$limit` mongod copies ahead of an `$unwind` that keeps every
/// document and has `after` behind it (`DocumentSourceUnwind`, measured
/// 8.2.11 2026-12-01 by explain): the least of the `$limit`s right behind
/// it, one copied there from behind another such `$unwind` included. A
/// `$skip` or `$addFields` between the two keeps the `$limit` back.
fn limit_behind(after: &[Bson]) -> Option<usize> {
    let mut limit = None::<usize>;
    for stage in after {
        if let Some(k) = paging_count(stage, "$limit") {
            limit = Some(limit.map_or(k, |l| l.min(k)));
        } else if !unwind_keeps_all(stage) {
            break;
        }
    }
    limit
}

thread_local! {
    /// The stages ahead of the `$facet` whose sub-pipelines run next
    /// (RM-1080).
    static FACET_AHEAD: std::cell::RefCell<Vec<Bson>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Holds the stages ahead of a `$facet` while it runs, for a caller that
/// runs the `$facet` itself (RM-1080).
pub fn facet_ahead(stages: &[Bson]) -> impl Drop {
    FacetAhead::set(stages)
}

/// The stages ahead of the `$facet` now running, for a caller that runs its
/// sub-pipelines: set each one with [`facet_ahead`] (RM-1080).
pub fn facet_ahead_stages() -> Vec<Bson> {
    FACET_AHEAD.with(|a| a.borrow().clone())
}

/// Holds the stages ahead of a `$facet` while it runs.
struct FacetAhead;

impl FacetAhead {
    fn set(ahead: &[Bson]) -> Self {
        FACET_AHEAD.with(|a| *a.borrow_mut() = ahead.to_vec());
        FacetAhead
    }
}

impl Drop for FacetAhead {
    fn drop(&mut self) {
        FACET_AHEAD.with(|a| a.borrow_mut().clear());
    }
}

/// The `$group` the stages ahead of a `$facet` end with, `$match`es after
/// it aside (they hand its documents on as it stored them), and whether it
/// ran in SBE (RM-1080).
fn facet_group(ahead: &[Bson]) -> Option<(&Bson, bool)> {
    let at = ahead
        .iter()
        .rposition(|st| !matches!(stage_name_of(st), "$match" | crate::sbe::ENGINE_STAGE))?;
    let spec = ahead[at].as_document()?.get("$group")?;
    // An SBE `$group` is followed by the marker closing its section.
    let sbe = ahead.len() > at + 1 && after_sbe_group(&ahead[..at + 2]);
    Some((spec, sbe))
}

/// How mongod runs a `$sort` of a pipeline: in which of its sorters, and
/// what that holds and counts of each document.
#[derive(Debug)]
pub(crate) struct SortPlan {
    /// `None`: an index gives the order, and mongod sorts nothing.
    pub source: Option<crate::sorter::SortSource>,
    /// The fields it keeps of each document; `None`: all.
    pub fields: Option<std::collections::BTreeSet<String>>,
    /// The fields an `$addFields` / `$set` before it wrote.
    pub added: Option<std::collections::BTreeSet<String>>,
    /// The fields a document it is given may have that are not in `fields`
    /// and yet are its own: the stages before it made them. `None`: all.
    pub made: Option<std::collections::BTreeSet<String>>,
    /// An SBE row of the whole document also holds the fields read by name
    /// beside it (RM-615).
    pub beside: Option<std::collections::BTreeSet<String>>,
    /// The `$limit` it takes in.
    pub limit: Option<usize>,
    /// Nothing but what the query takes in stands before it.
    pub first: bool,
    /// The `$sort` a `$setWindowFields` runs behind, which attaches each
    /// document's sort key as metadata.
    keys: bool,
}

impl SortPlan {
    /// The plan of the `$sort` by `spec` between the stages `before` and
    /// `after` it, with `later` the stages a caller runs after those.
    /// `leading`: the query layer's verdict on a leading sort
    /// ([`leading_sort`]); `sbe`: the stage is one the slot-based engine
    /// runs.
    pub(crate) fn of(
        spec: &Bson,
        before: &[Bson],
        after: &[Bson],
        later: &[Bson],
        leading: Option<(bool, bool)>,
        sbe: bool,
    ) -> SortPlan {
        use crate::sorter::SortSource;
        let first = before
            .iter()
            .all(|st| matches!(stage_name_of(st), "$match" | crate::sbe::ENGINE_STAGE));
        let source = match leading {
            // An index gives the order: mongod sorts nothing.
            Some((false, _)) if first => None,
            Some((true, true)) if first => Some(SortSource::Sbe),
            _ if sbe => Some(SortSource::Sbe),
            Some((true, false)) if first => Some(SortSource::QueryLayer),
            _ => Some(sort_source(before)),
        };
        let added: std::collections::BTreeSet<String> = before
            .iter()
            .filter_map(|st| st.as_document())
            .filter_map(|st| st.get("$addFields").or_else(|| st.get("$set")))
            .filter_map(Bson::as_document)
            .flat_map(|spec| spec.keys())
            .map(|k| k.split('.').next().unwrap_or(k).to_string())
            .collect();
        let reads = |stages: &[&[Bson]]| group::downstream_fields(&stages.concat());
        // An SBE sort's row holds the slots the stages after it read: not
        // a field only its key reads, nor one only a `$match` in front of
        // it read (measured 8.2.11, RM-504). Its key is a slot of its own.
        // The pipeline's sorters hold the fields its scan keeps: what the
        // whole pipeline reads.
        let fields = match source {
            None | Some(SortSource::QueryLayer) => None,
            Some(SortSource::Sbe) => reads(&[after, later]),
            Some(_) => {
                let this = [Bson::Document(bson::doc! {"$sort": spec.clone()})];
                reads(&[before, &this, after, later])
            }
        };
        let beside = (source == Some(SortSource::Sbe) && fields.is_none())
            .then(|| group::fields_beside_root(after))
            .flatten();
        // A window's sort behind nothing but `$match`es and another
        // `$sort` is the query layer's: mongod drops the sort in front
        // of it (measured 8.2.11: `[{$unwind: "$t"}, {$sort: {n: -1}},
        // {$setWindowFields: {sortBy: {n: 1}, ...}}]` lists no `$sort`).
        // A `$match` leads only where the query took the sort behind it
        // (measured 8.2.11, 2026-12-29: a `$limit` in front keeps both).
        let resorts = before.iter().any(|st| stage_name_of(st) == "$sort");
        let leads = (resorts || leading.is_some())
            && before.iter().all(|st| {
                matches!(
                    stage_name_of(st),
                    "$match" | "$sort" | crate::sbe::ENGINE_STAGE
                )
            });
        SortPlan {
            added: (source == Some(SortSource::Modified) && !added.is_empty()).then_some(added),
            source,
            fields,
            made: made_fields(before),
            beside,
            limit: limit_for_pushdown(after),
            first,
            keys: !leads && is_window_sort(spec),
        }
    }

    /// The sort is a stage of the pipeline's, in the classic engine, which
    /// counts each document's storage.
    pub(crate) fn of_pipeline(&self) -> bool {
        use crate::sorter::SortSource;
        matches!(
            self.source,
            Some(SortSource::Stored | SortSource::Modified | SortSource::Unwound)
        )
    }

    /// The sort attaches each document's sort key as metadata, which it
    /// counts and the window after it then holds; the query layer's does
    /// not (measured 8.2.11).
    pub(crate) fn keys_documents(&self) -> bool {
        self.of_pipeline() && self.keys
    }
}

/// The top-level fields the stages of `pipeline` add to the documents they are
/// given; `None` when one makes documents of its own (`$group`, `$project`).
fn made_fields(pipeline: &[Bson]) -> Option<std::collections::BTreeSet<String>> {
    let mut made = std::collections::BTreeSet::new();
    let mut add = |path: &str| {
        let top = path.trim_start_matches('$');
        made.insert(top.split('.').next().unwrap_or(top).to_string());
    };
    for stage in pipeline {
        let spec = stage.as_document().and_then(|d| d.values().next());
        match (stage_name_of(stage), spec) {
            (
                "$match"
                | "$sort"
                | "$limit"
                | "$skip"
                | "$unset"
                | "$redact"
                | "$sample"
                | crate::sbe::ENGINE_STAGE,
                _,
            ) => {}
            ("$addFields" | "$set", Some(Bson::Document(spec))) => {
                spec.keys().for_each(|k| add(k));
            }
            ("$setWindowFields", Some(Bson::Document(spec))) => {
                let output = spec.get_document("output").ok()?;
                output.keys().for_each(|k| add(k));
            }
            ("$unwind", Some(spec)) => {
                if let Some(Bson::String(at)) =
                    spec.as_document().and_then(|d| d.get("includeArrayIndex"))
                {
                    add(at);
                }
            }
            ("$lookup" | "$graphLookup", Some(Bson::Document(spec))) => {
                for name in ["as", "depthField"] {
                    if let Ok(field) = spec.get_str(name) {
                        add(field);
                    }
                }
            }
            _ => return None,
        }
    }
    Some(made)
}

/// What the classic `$sort` by `spec` counts of the documents of an SBE
/// `$group`: that engine hands it each as a document built field by field
/// from its slots (`MutableDocument`), over an empty BSON object (measured
/// 8.2.11: `[{$group: {_id: "$a"}}, {$sort: {_id: 1}}]` counts 245 bytes a
/// group, its 16-byte key included, RM-435).
pub(crate) fn sbe_group_sizes(
    docs: &[Document],
    spec: &Bson,
    group: Option<&Bson>,
) -> R<Vec<usize>> {
    let fields = sort_fields(spec)?;
    let backed = group.map(record_backed).unwrap_or_default();
    docs.iter()
        .map(|d| {
            let key: usize = sort_key_values(d, &fields)?
                .iter()
                .filter_map(Bson::as_document)
                .map(|k| docstore::sbe_built(k).approximate() - memlimit::document_size(k))
                .sum();
            Ok(docstore::sbe_built_over(d, &backed).for_sorter() + key)
        })
        .collect()
}

/// Whether `before` ends with the SBE section [`crate::sbe::mark`] closes
/// after a `$group`: the documents it hands on are SBE's output.
pub(crate) fn after_sbe_group(before: &[Bson]) -> bool {
    let engine = |st: &Bson, on: bool| {
        st.as_document()
            .and_then(|d| d.get(crate::sbe::ENGINE_STAGE))
            .and_then(Bson::as_bool)
            == Some(on)
    };
    match before {
        [.., group, last] => {
            // The marker that opened the section may be in a run before
            // this one (a `$lookup` ahead of the `$group` splits them).
            engine(last, false) && stage_name_of(group) == "$group"
        }
        _ => false,
    }
}

/// The `$group` spec of the SBE section [`after_sbe_group`] sees at the end
/// of `before`.
pub(crate) fn sbe_group_of(before: &[Bson]) -> Option<&Bson> {
    match before {
        [.., group, _] => group.as_document()?.get("$group"),
        _ => None,
    }
}

/// The output fields of a `$group` whose values SBE takes from the record
/// as the record's own BSON: a `$push`, `$addToSet`, `$first`, `$last`,
/// `$min` or `$max` of `$$ROOT` or of a field path (`gen_accumulator.cpp`
/// reads them from the scan's record or field slots, not from an object it
/// builds), and of an object whose fields are such paths, the fields that are.
fn record_backed(group: &Bson) -> std::collections::BTreeMap<String, docstore::Backed> {
    use docstore::Backed;
    let mut out = std::collections::BTreeMap::new();
    let Some(spec) = group.as_document() else {
        return out;
    };
    let is_path = |v: &Bson| {
        matches!(v, Bson::String(a) if a.starts_with('$') && !a.starts_with("$$")
            || a == "$$ROOT" || a == "$$CURRENT")
    };
    for (name, acc) in spec {
        if name == "_id" {
            continue;
        }
        let Some((op, arg)) = acc.as_document().and_then(|d| d.iter().next()) else {
            continue;
        };
        if !matches!(
            op.as_str(),
            "$push" | "$addToSet" | "$first" | "$last" | "$min" | "$max"
        ) {
            continue;
        }
        if is_path(arg) {
            out.insert(name.clone(), Backed::Whole);
        } else if let Bson::Document(obj) = arg {
            if !obj.is_empty() && !obj.keys().any(|k| k.starts_with('$')) {
                let fields: std::collections::BTreeSet<String> = obj
                    .iter()
                    .filter(|(_, v)| is_path(v))
                    .map(|(k, _)| k.clone())
                    .collect();
                if !fields.is_empty() {
                    out.insert(name.clone(), Backed::Fields(fields));
                }
            }
        }
    }
    out
}

/// Which of mongod's sorts a `$sort` after `before` is, for what each
/// document counts (`sorter`): the stages that change a document leave it
/// counted for its cache.
fn sort_source(before: &[Bson]) -> crate::sorter::SortSource {
    use crate::sorter::SortSource;
    let mut source = SortSource::Stored;
    for stage in before {
        source = match (stage_name_of(stage), source) {
            ("$unwind", _) => SortSource::Unwound,
            // A `$unset` in front is the scan's projection: its documents
            // are read as new BSON (measured 8.2.11, RM-408).
            ("$addFields" | "$set", SortSource::Stored) => SortSource::Modified,
            (
                "$match"
                | "$limit"
                | "$skip"
                | "$sort"
                | "$addFields"
                | "$set"
                | "$unset"
                | "$_secantusSortKey"
                | crate::sbe::ENGINE_STAGE,
                s,
            ) => s,
            // A stage that builds new documents: counted as read, the least
            // mongod counts.
            _ => SortSource::Stored,
        };
    }
    source
}

thread_local! {
    /// Whether the leading `$sort` of the pipeline the caller runs next is a
    /// blocking sort in mongod's plan (`Some(true)`) or read from an index
    /// (`Some(false)`).
    static LEADING_SORT: std::cell::Cell<Option<(bool, bool)>> = const { std::cell::Cell::new(None) };
}

thread_local! {
    /// What the query layer's blocking sort took in for the pipeline the
    /// caller runs next, in the order its plan gave it (RM-399).
    static LEADING_INPUT: std::cell::RefCell<Option<Vec<Document>>> =
        const { std::cell::RefCell::new(None) };
}

/// Forgets an unread leading-sort verdict, and its input, when dropped.
pub struct LeadingSort;

impl LeadingSort {
    /// The documents the query layer's sort took in, in its plan's order:
    /// a sort with a limit counts what mongod's top-k sorter does over them,
    /// which depends on that order and on the documents the limit leaves
    /// out (RM-399). For a `$setWindowFields`, that its documents come
    /// sorted already.
    pub fn with_input(self, input: Option<Vec<Document>>) -> Self {
        LEADING_INPUT.with(|l| *l.borrow_mut() = input);
        self
    }
}

impl Drop for LeadingSort {
    fn drop(&mut self) {
        LEADING_SORT.with(|l| l.set(None));
        LEADING_INPUT.with(|l| l.borrow_mut().take());
    }
}

/// The next pipeline's leading `$sort` is a blocking sort (`true`) or read
/// in order from an index (`false`), as mongod's query layer plans it, and
/// whether that layer runs in SBE; until the guard drops.
pub fn leading_sort(blocking: bool, sbe: bool) -> LeadingSort {
    LEADING_SORT.with(|l| l.set(Some((blocking, sbe))));
    LeadingSort
}

/// `$sort` held to its memory budget (RM-315): mongod's external sorter,
/// which spills to disk or refuses (292).
#[allow(clippy::too_many_arguments)]
fn budgeted_sort_stage(
    docs: Vec<Document>,
    spec: &Bson,
    source: crate::sorter::SortSource,
    fields: Option<&std::collections::BTreeSet<String>>,
    (added, made): (
        Option<&std::collections::BTreeSet<String>>,
        Option<&std::collections::BTreeSet<String>>,
    ),
    sizes: Option<&[usize]>,
    limit: Option<usize>,
    beside: Option<&std::collections::BTreeSet<String>>,
) -> R<(Vec<Document>, Vec<usize>)> {
    let sizing = crate::sorter::Sizing {
        made,
        beside,
        sizes,
        source,
        fields,
        budget: crate::memlimit::budgets().sort,
        added,
    };
    crate::sorter::sort_documents_placed(docs, spec, &sizing, limit)
}

pub(crate) fn sort_stage(docs: Vec<Document>, spec: &Bson) -> R<Vec<Document>> {
    let fields = sort_fields(spec)?;
    // Materialise each doc's sort-key values once, and bail if any key holds
    // a value `order` won't faithfully order (Decimal128 / exotic types) --
    // keeps the comparator total.
    let mut keyed: Vec<(Vec<Bson>, Document)> = Vec::with_capacity(docs.len());
    for d in docs {
        keyed.push((sort_key_values(&d, &fields)?, d));
    }
    // Stable sort matching Python's Timsort over the tuple of directed keys.
    keyed.sort_by(|(ka, _), (kb, _)| {
        for (i, (_, rev)) in fields.iter().enumerate() {
            let c = order::cmp(&ka[i], &kb[i]);
            let c = if *rev { c.reverse() } else { c };
            if c != Ordering::Equal {
                return c;
            }
        }
        Ordering::Equal
    });
    Ok(keyed.into_iter().map(|(_, d)| d).collect())
}

// --- $unwind (mirrors aggregate._stage_unwind) --------------------------

/// `$unwind`'s path, `preserveNullAndEmptyArrays` and `includeArrayIndex`.
fn unwind_spec(spec: &Bson) -> R<(String, bool, Option<String>)> {
    Ok(match spec {
        Bson::String(s) => {
            if !s.starts_with('$') {
                return Err(Fallback::Defer); // bare path -> Python raises 28818
            }
            (s.trim_start_matches('$').to_string(), false, None)
        }
        Bson::Document(d) => {
            let Some(Bson::String(raw)) = d.get("path") else {
                return Err(Fallback::Defer); // non-string path -> Python raises 28808
            };
            if !raw.starts_with('$') {
                return Err(Fallback::Defer); // bare path -> Python raises 28818
            }
            let preserve = match d.get("preserveNullAndEmptyArrays") {
                None => false,
                Some(Bson::Boolean(b)) => *b,
                _ => return Err(Fallback::Defer), // non-bool -> Python raises 28809
            };
            let include = match d.get("includeArrayIndex") {
                None | Some(Bson::Null) => None,
                // A non-empty, non-`$`-prefixed string; else defer (28810 / 28822).
                Some(Bson::String(s)) if !s.is_empty() && !s.starts_with('$') => Some(s.clone()),
                _ => return Err(Fallback::Defer),
            };
            (raw.trim_start_matches('$').to_string(), preserve, include)
        }
        _ => return Err(Fallback::Defer),
    })
}

/// The value at a dotted path as `Document::getNestedField` finds it: through
/// documents alone, so a number names no place in an array.
fn nested<'a>(doc: &'a Document, path: &str) -> Option<&'a Bson> {
    match path.split_once('.') {
        None => doc.get(path),
        Some((head, rest)) => match doc.get(head)? {
            Bson::Document(d) => nested(d, rest),
            _ => None,
        },
    }
}

/// `MutableDocument::setNestedField`: whatever on the way to the last name is
/// not a document becomes an empty one.
fn set_nested(doc: &mut Document, path: &str, value: Bson) {
    let Some((head, rest)) = path.split_once('.') else {
        doc.insert(path, value);
        return;
    };
    if !matches!(doc.get(head), Some(Bson::Document(_))) {
        doc.insert(head, Document::new());
    }
    if let Some(Bson::Document(d)) = doc.get_mut(head) {
        set_nested(d, rest, value);
    }
}

thread_local! {
    /// The place in its whole array of the first element the next `$unwind`
    /// is given ([`unwind_from`]).
    static UNWIND_FROM: std::cell::Cell<i64> = const { std::cell::Cell::new(0) };
}

/// The next `$unwind` to run is given the elements of its array from `at` on.
pub fn unwind_from(at: usize) {
    UNWIND_FROM.with(|f| f.set(at as i64));
}

/// A document whose array an `$unwind` is given some of at a time.
pub struct Slices {
    base: Document,
    path: String,
    rest: std::vec::IntoIter<Bson>,
    at: usize,
    /// How many are given at once.
    each: usize,
}

impl Slices {
    /// `doc`, if the documents an `$unwind` by `spec` makes of it come to
    /// more than `bytes`; else `doc` back. Its array begins at `at` of the
    /// whole one.
    pub fn of(mut doc: Document, spec: &Bson, bytes: usize, at: usize) -> Result<Slices, Document> {
        let Ok((path, _, _)) = unwind_spec(spec) else {
            return Err(doc);
        };
        let n = match nested(&doc, &path) {
            Some(Bson::Array(items)) if items.len() > 1 => items.len(),
            _ => return Err(doc),
        };
        let whole = crate::memlimit::bson_len(&doc);
        if whole.saturating_mul(n) <= bytes {
            return Err(doc);
        }
        let Some(Bson::Array(items)) = nested_mut(&mut doc, &path).map(std::mem::take) else {
            return Err(doc);
        };
        let each = crate::memlimit::bson_len(&doc) + whole / n;
        Ok(Slices {
            base: doc,
            path,
            rest: items.into_iter(),
            at,
            each: (bytes / each).max(1),
        })
    }

    /// The place of the next element ([`unwind_from`]).
    pub fn given(&self) -> usize {
        self.at
    }

    /// The document with the next of its array's elements.
    pub fn next_slice(&mut self) -> Option<Document> {
        let items: Vec<Bson> = self.rest.by_ref().take(self.each).collect();
        if items.is_empty() {
            return None;
        }
        self.at += items.len();
        let mut doc = match self.rest.len() {
            0 => std::mem::take(&mut self.base),
            _ => self.base.clone(),
        };
        if let Some(place) = nested_mut(&mut doc, &self.path) {
            *place = Bson::Array(items);
        }
        Some(doc)
    }
}

/// [`nested`], to change.
fn nested_mut<'a>(doc: &'a mut Document, path: &str) -> Option<&'a mut Bson> {
    match path.split_once('.') {
        None => doc.get_mut(path),
        Some((head, rest)) => match doc.get_mut(head)? {
            Bson::Document(d) => nested_mut(d, rest),
            _ => None,
        },
    }
}

fn unwind_stage(docs: Vec<Document>, spec: &Bson) -> R<Vec<Document>> {
    let from = UNWIND_FROM.with(|f| f.replace(0));
    let (path, preserve_null, include_index) = unwind_spec(spec)?;
    let mut out: Vec<Document> = Vec::new();
    for mut doc in docs {
        match nested(&doc, &path) {
            Some(Bson::Array(arr)) => {
                if arr.is_empty() {
                    if preserve_null {
                        // The index may be written where the array was, and
                        // then has its place among the fields.
                        if let Some(idx) = &include_index {
                            set_nested(&mut doc, &path, Bson::Undefined);
                            set_nested(&mut doc, idx, Bson::Null);
                        }
                        if include_index.is_none()
                            || matches!(nested(&doc, &path), Some(Bson::Undefined))
                        {
                            paths::unset_path(&mut doc, &path);
                        }
                        out.push(doc);
                    }
                    continue;
                }
                // Each document given is a copy of this one with an element
                // where the array was, so the array goes first: a copy of it
                // for each of its own elements would be the square of its
                // length.
                let arr = arr.clone();
                let whole = match crate::memlimit::made_is_limited() {
                    true => crate::memlimit::bson_len(&doc),
                    false => 0,
                };
                set_nested(&mut doc, &path, Bson::Null);
                if whole > 0 {
                    let each = crate::memlimit::bson_len(&doc);
                    crate::memlimit::made(each.saturating_mul(arr.len()).saturating_add(whole))?;
                }
                out.reserve(arr.len());
                for (i, elem) in arr.into_iter().enumerate() {
                    let mut new = doc.clone();
                    set_nested(&mut new, &path, elem);
                    if let Some(idx) = &include_index {
                        set_nested(&mut new, idx, Bson::Int64(from + i as i64));
                    }
                    out.push(new);
                }
            }
            None | Some(Bson::Null) if !preserve_null => {}
            _ => {
                if let Some(idx) = &include_index {
                    set_nested(&mut doc, idx, Bson::Null);
                }
                out.push(doc);
            }
        }
    }
    Ok(out)
}

/// A copy of a stage's input, for a second run over it, while there is memory
/// for one.
pub fn copied(docs: &[Document]) -> Result<Vec<Document>, deadline::MaxTimeMsExpired> {
    docs.iter()
        .map(|d| deadline::check_memory().map(|()| d.clone()))
        .collect()
}

/// Map each input doc through `f`, passing it **by value** so stages that only
/// add/remove fields can mutate the doc in place instead of cloning it.
fn map_docs(docs: Vec<Document>, mut f: impl FnMut(Document) -> R<Document>) -> R<Vec<Document>> {
    let mut out = Vec::with_capacity(docs.len());
    for d in docs {
        deadline::check()?;
        out.push(f(d)?);
    }
    Ok(out)
}

fn spec_doc(spec: &Bson) -> R<&Document> {
    match spec {
        Bson::Document(d) => Ok(d),
        _ => Err(Fallback::Defer),
    }
}

/// `int(spec)` for $limit/$skip, restricted to non-negative integers (negative
/// values hit Python's slice semantics — deferred; floats also defer).
/// A `$limit` / `$skip` argument, mongod-style: an int or a whole-number double
/// is the count; a bool / non-number, a fractional double, or a negative value
/// defers to the Python oracle (which raises mongod's 5107201 / 5107200). `$limit`
/// additionally rejects zero at the call site (15958).
fn stage_nonneg_int(spec: &Bson) -> R<usize> {
    let n = match spec {
        Bson::Int32(n) => *n as i64,
        Bson::Int64(n) => *n,
        Bson::Double(d) if d.is_finite() && d.fract() == 0.0 => *d as i64,
        // A decimal IS a number here: mongod runs `$skip: Decimal128("2")`
        // (probed 6.0.16), and the pure engine accepts it too, so deferring
        // would answer a generic BadValue on the Rust server where mongod
        // answers rows.
        Bson::Decimal128(d) => match d.to_string().parse::<f64>() {
            Ok(v) if v.is_finite() && v.fract() == 0.0 => v as i64,
            _ => return Err(Fallback::Defer),
        },
        _ => return Err(Fallback::Defer), // bool / fractional / non-number
    };
    if n < 0 {
        return Err(Fallback::Defer); // Python raises "Expected a non-negative number"
    }
    Ok(n as usize)
}

fn unset_paths(spec: &Bson) -> R<Vec<String>> {
    match spec {
        Bson::String(s) => Ok(vec![s.clone()]),
        Bson::Array(a) => {
            let mut out = Vec::with_capacity(a.len());
            for v in a {
                match v {
                    Bson::String(s) => out.push(s.clone()),
                    _ => return Err(Fallback::Defer),
                }
            }
            Ok(out)
        }
        _ => Err(Fallback::Defer),
    }
}

pub(crate) fn add_fields_one(mut doc: Document, spec: &Document, vars: &Vars) -> R<Document> {
    // Every field is evaluated against the ORIGINAL doc (matching Python — a
    // computed field doesn't see another set in the same stage), so evaluate all
    // expressions first, then mutate `doc` in place rather than cloning it.
    let mut computed: Vec<(String, expressions::Field)> = Vec::with_capacity(spec.len());
    add_fields_collect(spec, "", &doc, vars, &mut computed)?;
    for (path, v) in computed {
        // A MISSING value (e.g. a `$getField` on an absent field): mongod omits
        // the field, but makes the documents its path goes through
        // (`{$set: {"a.b": "$none"}}` leaves `a: {}`, in place of a scalar
        // too; measured 8.2.11, 2026-12-28). A real `undefined` is a value,
        // and is written (RM-635).
        let parts: Vec<&str> = path.split('.').collect();
        add_field_at(&mut doc, &parts, v.as_value());
    }
    Ok(doc)
}

/// The `path: value` pairs a `$addFields` specification stands for.
///
/// A document that is not an expression is more specification, not a value:
/// `{b: {d: 3}}` sets `b.d` and leaves the rest of `b` alone (measured
/// 8.2.11, 2026-10-12, where it had replaced `b`).
fn add_fields_collect(
    spec: &Document,
    prefix: &str,
    doc: &Document,
    vars: &Vars,
    out: &mut Vec<(String, expressions::Field)>,
) -> R<()> {
    for (name, expr) in spec {
        let path = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{prefix}.{name}")
        };
        match expr {
            Bson::Document(inner)
                if !inner.is_empty()
                    && !inner.keys().any(|k| k.starts_with('$'))
                    && crate::bsondoc::carrier_bytes(inner).is_none() =>
            {
                add_fields_collect(inner, &path, doc, vars, out)?;
            }
            // `evaluate_or_missing`: a direct field path that doesn't exist is
            // MISSING, not null, and mongod omits the key rather than adding it.
            _ => out.push((path, expressions::evaluate_field(doc, expr, vars)?)),
        }
    }
    Ok(())
}

/// Set a dotted path the way the aggregation stages do, which is not the way
/// an update's `$set` does. A component is always a field name, never an
/// array index; an array on the way is entered and every element is given the
/// field; and anything else on the way is replaced by a document that can hold
/// it. So over `{a: 5, arr: [1, 2]}`, `a.b` makes `a: {b: ..}` and `arr.0`
/// makes `arr: [{0: ..}, {0: ..}]` (measured 8.2.11, 2026-10-12).
pub fn set_added_field(doc: &mut Document, path: &str, value: &Bson) {
    let parts: Vec<&str> = path.split('.').collect();
    add_field_at(doc, &parts, Some(value));
}

pub(crate) fn add_field_at(doc: &mut Document, parts: &[&str], value: Option<&Bson>) {
    let Some((head, rest)) = parts.split_first() else {
        return;
    };
    if rest.is_empty() {
        match value {
            Some(value) => {
                doc.insert(*head, value.clone());
            }
            None => {
                doc.remove(*head);
            }
        }
        return;
    }
    let child = doc
        .entry((*head).to_string())
        .or_insert_with(|| Bson::Document(Document::new()));
    add_field_into(child, rest, value);
}

fn add_field_into(holder: &mut Bson, rest: &[&str], value: Option<&Bson>) {
    match holder {
        Bson::Document(d) => add_field_at(d, rest, value),
        Bson::Array(items) => {
            for item in items {
                add_field_into(item, rest, value);
            }
        }
        other => {
            let mut d = Document::new();
            add_field_at(&mut d, rest, value);
            *other = Bson::Document(d);
        }
    }
}

fn replace_root_one(doc: &Document, expr: &Bson, vars: &Vars, subject: &str) -> R<Document> {
    // A `newRoot` that resolves to nothing stays missing, which mongod
    // 8.2.11 names `MISSING` / 'missing'; a stored `undefined` is a value
    // (RM-622).
    let (rendered, type_name) = match crate::expressions::evaluate_field(doc, expr, vars)? {
        crate::expressions::Field::Value(Bson::Document(d)) => return Ok(d),
        crate::expressions::Field::Value(other) => (
            render_value_compact(&other),
            crate::query::bson_type_name(&other),
        ),
        crate::expressions::Field::Missing => ("MISSING".to_string(), "missing"),
    };
    Err(Fallback::mongo(
        40228,
        format!(
            "{subject}  must evaluate to an object, but resulting value was: {rendered}. \
             Type of resulting value: '{type_name}'. Input document: {}",
            render_value_compact(&Bson::Document(input_document(doc, expr)))
        ),
    ))
}

/// What the documents a stage receives are, for the `Input document:` a
/// `$replaceRoot` error names (RM-809, measured 8.2.11).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Shape {
    /// The collection's documents, behind only `$match`es: mongod's
    /// dependency analysis projects them to the paths the stage reads,
    /// `$x.b` over `{_id: 1, x: {a: 1, b: 1}}` naming `{x: {b: 1}}`.
    Source,
    /// A root an earlier `$replaceRoot` / `$replaceWith` built: no
    /// projection reaches it, so the whole of it is named.
    Built,
    /// Anything else: pruned to the top-level fields the stage reads.
    Other,
}

fn input_shape_at(before: &[Bson]) -> Shape {
    if before.iter().all(|st| stage_name_of(st) == "$match") {
        Shape::Source
    } else if before
        .iter()
        .any(|st| matches!(stage_name_of(st), "$replaceRoot" | "$replaceWith"))
    {
        Shape::Built
    } else {
        Shape::Other
    }
}

/// Run the next pipeline(s) on this thread as the part of a pipeline that
/// comes behind `before`, for a caller that runs a pipeline a few stages
/// at a time (the streaming cursor): the [`Shape`] its stages see is the
/// whole pipeline's, not the slice's.
pub fn behind_stages(before: &[Bson]) -> impl Drop {
    BehindStages(BEHIND.with(|b| b.replace(Some(input_shape_at(before)))))
}

struct BehindStages(Option<Shape>);

impl Drop for BehindStages {
    fn drop(&mut self) {
        BEHIND.with(|b| b.set(self.0));
    }
}

/// The shape of the stages [`behind_stages`] names, combined with those
/// before the stage in its own slice.
fn shape_behind(behind: Option<Shape>, local: Shape) -> Shape {
    match (behind, local) {
        (None | Some(Shape::Source), local) => local,
        (_, Shape::Built) | (Some(Shape::Built), _) => Shape::Built,
        (Some(Shape::Other), _) => Shape::Other,
    }
}

thread_local! {
    static BEHIND: std::cell::Cell<Option<Shape>> = const { std::cell::Cell::new(None) };
    static INPUT_SHAPE: std::cell::Cell<Shape> = const { std::cell::Cell::new(Shape::Other) };
}

/// Sets [`INPUT_SHAPE`] while alive, restoring the previous value on drop.
struct InputShape(Shape);

impl InputShape {
    fn set(shape: Shape) -> Self {
        InputShape(INPUT_SHAPE.with(|w| w.replace(shape)))
    }
}

impl Drop for InputShape {
    fn drop(&mut self) {
        INPUT_SHAPE.with(|w| w.set(self.0));
    }
}

thread_local! {
    /// Whether the pipeline running on this thread is an update's or a change stream's
    /// (`with_whole_input_documents`).
    static WHOLE_INPUT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Sets [`WHOLE_INPUT`] while alive, restoring the previous value on drop.
struct WholeInput(bool);

impl WholeInput {
    fn set() -> Self {
        WholeInput(WHOLE_INPUT.with(|w| w.replace(true)))
    }
}

impl Drop for WholeInput {
    fn drop(&mut self) {
        WHOLE_INPUT.with(|w| w.set(self.0));
    }
}

/// The stage and carried fields of a `$_secantusCarry` around a
/// `$replaceRoot` / `$replaceWith` that builds its root from an
/// expression object.
fn carried_root(name: &str, spec: &Bson) -> Option<(String, Bson, Vec<String>)> {
    if name != "$_secantusCarry" {
        return None;
    }
    let carry = spec.as_document()?;
    let inner = carry.get_document("stage").ok()?;
    let (inner_name, inner_spec) = inner.iter().next()?;
    let root = match inner_name.as_str() {
        "$replaceRoot" => inner_spec.as_document()?.get("newRoot")?,
        "$replaceWith" => inner_spec,
        _ => return None,
    };
    // An expression object builds a storage of its own; a field path hands
    // on the storage of the sub-document the field holds.
    let built = match root {
        Bson::Document(e) => !e.keys().next().is_some_and(|k| k.starts_with('$')),
        Bson::String(p) => p.starts_with('$') && !p.starts_with("$$"),
        _ => false,
    };
    let mut fields: Vec<String> = match carry.get("fields") {
        None => Vec::new(),
        Some(Bson::Array(f)) => f
            .iter()
            .filter_map(|f| f.as_str().map(str::to_string))
            .collect(),
        Some(_) => return None,
    };
    // The metadata the command layer hands on as fields.
    fields.extend(
        [
            windowfields::SORT_KEY_FIELD,
            windowfields::NO_SORT_KEY_FIELD,
            crate::hybrid::SCORE,
            crate::hybrid::SCORE_DETAILS,
            SEARCH_SCORE,
        ]
        .map(str::to_string),
    );
    built.then(|| (inner_name.clone(), inner_spec.clone(), fields))
}

/// The hidden field a document a `$vectorSearch` found carries its score in.
pub const SEARCH_SCORE: &str = "__secantus_meta_vectorSearchScore";

/// The hidden field of a document that takes its hidden fields with it where
/// `$$ROOT` puts it into another, as mongod's take their metadata.
pub const HELD: &str = "__secantus_meta_held";

/// Take the hidden fields off `docs`, the ones a `$facet` pipeline ends with:
/// their metadata is no part of what the facet lists, but where it is held
/// for a later stage to bring back.
pub fn drop_metadata(docs: &mut [Document]) {
    for d in docs {
        if d.contains_key(HELD) || !d.keys().any(|k| crate::docstore::is_metadata(k)) {
            continue;
        }
        let kept = std::mem::take(d).into_iter();
        *d = kept
            .filter(|(k, _)| !crate::docstore::is_metadata(k))
            .collect();
    }
}

/// `d` without the hidden fields the documents in it hold, and the mark
/// [`HELD`] itself.
fn released(mut d: Document) -> Document {
    fn holds(v: &Bson) -> bool {
        match v {
            Bson::Document(d) => d.iter().any(|(k, v)| k == HELD || holds(v)),
            Bson::Array(items) => items.iter().any(holds),
            _ => false,
        }
    }
    fn release(v: &mut Bson) {
        match v {
            Bson::Document(d) => {
                if d.contains_key(HELD) {
                    *d = std::mem::take(d)
                        .into_iter()
                        .filter(|(k, _)| !k.starts_with("__secantus_meta_"))
                        .collect();
                }
                d.iter_mut().for_each(|(_, v)| release(v));
            }
            Bson::Array(items) => items.iter_mut().for_each(release),
            _ => {}
        }
    }
    if d.remove(HELD).is_some() {
        // One made the root again came with the score a stage set, which the
        // stage that made new documents was taken to have ended.
        d.remove(crate::hybrid::SCORE);
        d.remove(crate::hybrid::SCORE_DETAILS);
    }
    // A document mostly holds none, and is left as it is encoded.
    if d.values().any(holds) {
        d.iter_mut().for_each(|(_, v)| release(v));
    }
    d
}

/// The sort key mongod's query layer attaches to each document it hands
/// the pipeline when a stage after a new root built around `$$ROOT` reads
/// the sort key: that root holds the input's storage, metadata and all
/// (RM-893). The dependency analysis cannot see past the new root, so the
/// query computes the key: the pushed-down `$sort`'s, or the empty pattern's
/// (`SORT_KEY_GENERATOR <- COLLSCAN`, an empty array) with no sort.
/// Measured 8.2.11, `[{$replaceRoot: {newRoot: {docs: "$$ROOT"}}},
/// {$setWindowFields: {sortBy: {order: 1}, output: {r: {$rank: {}}}}}]`:
/// each wrapped document 311 bytes over its storage (255 + 56), and 255 +
/// the key behind a leading `$sort`. A `$group` ahead builds documents with
/// none.
fn scanned_sort_keys(
    before: &[Bson],
    after: &[Bson],
    docs: &[Document],
    stores: &mut [docstore::Stored],
) -> R<()> {
    // The stages the caller runs after these (the command layer's split
    // pipeline, or an explain's run of a prefix) count as well.
    let mut after: Vec<Bson> = after.to_vec();
    DOWNSTREAM.with(|d| after.extend(d.borrow().iter().cloned()));
    let reads = stages_read_sort_key(&after) || SORT_KEY_READ_AFTER.with(std::cell::Cell::get);
    let carried = before.iter().all(|st| {
        matches!(
            stage_name_of(st),
            "$match"
                | "$sort"
                | "$_secantusSortKey"
                | "$project"
                | "$addFields"
                | "$set"
                | "$unset"
                | "$unwind"
                | "$limit"
                | "$skip"
        )
    });
    if !reads || !carried {
        return Ok(());
    }
    // The query layer's sort: one ahead of every stage but `$match`es.
    let sort = before
        .iter()
        .take_while(|st| matches!(stage_name_of(st), "$match" | "$sort"))
        .filter_map(|st| st.as_document().and_then(|d| d.get("$sort")))
        .last();
    let fields = match sort {
        Some(spec) => Some(sort_fields(spec)?),
        None => None,
    };
    for (s, d) in stores.iter_mut().zip(docs) {
        if s.metadata() != 0 {
            continue;
        }
        let key = match &fields {
            Some(f) => {
                let mut key = sort_key_values(d, f)?;
                match key.len() {
                    1 => key.pop().expect("one part"),
                    _ => Bson::Array(key),
                }
            }
            None => Bson::Array(Vec::new()),
        };
        s.set_metadata(memlimit::SORT_KEY_METADATA + memlimit::classic_size(&key));
    }
    Ok(())
}

/// Whether a stage reads `{$meta: "sortKey"}` anywhere in its spec: as
/// written, or as the command layer's rewrite to the hidden field.
fn reads_sort_key(value: &Bson) -> bool {
    match value {
        Bson::String(s) => s
            .strip_prefix('$')
            .is_some_and(|p| p == crate::windowfields::SORT_KEY_FIELD),
        Bson::Document(d) => {
            (d.len() == 1 && matches!(d.get("$meta"), Some(Bson::String(m)) if m == "sortKey"))
                || d.values().any(reads_sort_key)
        }
        Bson::Array(a) => a.iter().any(reads_sort_key),
        _ => false,
    }
}

/// Run `f`, an update's pipeline: mongod runs no dependency analysis over
/// an update pipeline, so a `$replaceWith` that fails names the WHOLE input
/// document (measured 8.2.11), where an `aggregate` names the fields it read.
pub fn with_whole_input_documents<T>(f: impl FnOnce() -> T) -> T {
    let _r = WholeInput::set();
    f()
}

/// The document mongod names in `Input document:` -- the input PRUNED to the
/// fields the expression actually reads (the whole of it in an update's
/// pipeline, [`with_whole_input_documents`]).
///
/// mongod runs its dependency analysis before the stage, so the message names
/// the pruned document, not the stored one: `{_id: 1, n: 1}` with
/// `newRoot: "$n"` reports `{n: 1}`. Field order follows the DOCUMENT, an
/// absent path is omitted rather than rendered null, and a referenced parent
/// subsumes a referenced child. Mirrors `aggregate._input_document`.
fn input_document(doc: &Document, expr: &Bson) -> Document {
    let shape = INPUT_SHAPE.with(std::cell::Cell::get);
    if WHOLE_INPUT.with(std::cell::Cell::get) || shape == Shape::Built {
        // The metadata this server keeps as hidden fields is not part of
        // the document mongod names.
        return doc
            .iter()
            .filter(|(k, _)| !k.starts_with("__secantus_meta_"))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
    }
    let mut paths = Vec::new();
    if expression_field_paths(expr, &mut paths).is_none() {
        return doc.clone();
    }
    // A path whose ancestor is also read adds nothing -- keeping both would
    // narrow `a` to `a.b`, where mongod keeps the whole of `a`.
    let roots: Vec<&String> = paths
        .iter()
        .filter(|p| {
            !paths
                .iter()
                .any(|other| *other != **p && p.starts_with(&format!("{other}.")))
        })
        .collect();
    if shape == Shape::Source {
        let roots: Vec<&str> = roots.iter().map(|p| p.as_str()).collect();
        return project_paths(doc, &roots);
    }
    let mut out = Document::new();
    for (key, value) in doc {
        if roots
            .iter()
            .any(|p| *p == key || p.starts_with(&format!("{key}.")))
        {
            out.insert(key.clone(), value.clone());
        }
    }
    out
}

/// `doc` narrowed to `paths` (none an ancestor of another), in the
/// document's field order, as mongod's dependency projection builds it: a
/// path through an array narrows each element that is a document, and an
/// absent path is left out.
fn project_paths(doc: &Document, paths: &[&str]) -> Document {
    let mut out = Document::new();
    for (key, value) in doc {
        if key.starts_with("__secantus_meta_") {
            continue;
        }
        let rests: Vec<&str> = paths
            .iter()
            .filter_map(|p| {
                if *p == key {
                    Some("")
                } else {
                    p.strip_prefix(key.as_str())?.strip_prefix('.')
                }
            })
            .collect();
        if rests.is_empty() {
            continue;
        }
        if rests.contains(&"") {
            out.insert(key.clone(), value.clone());
            continue;
        }
        if let Some(v) = project_value(value, &rests) {
            out.insert(key.clone(), v);
        }
    }
    out
}

fn project_value(value: &Bson, rests: &[&str]) -> Option<Bson> {
    match value {
        Bson::Document(d) => Some(Bson::Document(project_paths(d, rests))),
        Bson::Array(items) => Some(Bson::Array(
            items
                .iter()
                .filter_map(|it| match it {
                    Bson::Document(_) | Bson::Array(_) => project_value(it, rests),
                    _ => None,
                })
                .collect(),
        )),
        _ => None,
    }
}

/// Collect the field paths an expression reads. `None` means it reads the WHOLE
/// document (a bare `$$ROOT` / `$$CURRENT`), which cannot be pruned.
fn expression_field_paths(expr: &Bson, out: &mut Vec<String>) -> Option<()> {
    match expr {
        Bson::String(s) => {
            if let Some(var) = s.strip_prefix("$$") {
                let (head, rest) = match var.split_once('.') {
                    Some((h, r)) => (h, Some(r)),
                    None => (var, None),
                };
                if head == "ROOT" || head == "CURRENT" {
                    // A bare `$$ROOT` reads the WHOLE document and cannot be
                    // pruned; `$$ROOT.a` is an ordinary path read.
                    out.push(rest?.to_string());
                }
            } else if let Some(path) = s.strip_prefix('$') {
                out.push(path.to_string());
            }
            Some(())
        }
        Bson::Document(d) => {
            if d.len() == 1 && d.contains_key("$literal") {
                return Some(());
            }
            // A `$getField` of no `input` reads the document itself.
            if let Some(arg) = d.get("$getField") {
                if !matches!(arg, Bson::Document(a) if a.contains_key("input")) {
                    return None;
                }
            }
            for (_, value) in d {
                expression_field_paths(value, out)?;
            }
            Some(())
        }
        Bson::Array(a) => {
            for item in a {
                expression_field_paths(item, out)?;
            }
            Some(())
        }
        _ => Some(()),
    }
}

// --- $project (mirrors aggregate._project_one) --------------------------

/// A `{$meta: ...}`, or the read of a field the command layer put in its
/// place (`agg_meta`'s `__secantus_meta_recordId` / `__secantus_meta_indexKey`).
fn is_metadata(v: &Bson) -> bool {
    crate::projection::meta_spec(v).is_some()
        || matches!(v, Bson::String(s) if s.starts_with("$__secantus_meta_"))
}

fn project_one(doc: &Document, spec: &Document, vars: &Vars) -> R<Document> {
    // A sub-document is a sub-projection, classified leaf by leaf:
    // `{a: {b: 1}}` includes `a.b`, `{a: {b: 0}}` excludes it, and
    // `{a: {z: "$x"}}` computes `a.z` (mongod 8.2.11, 2026-10-23). It used to
    // be computed as a literal document, so `{a: {b: 1}}` returned `b: 1`
    // whatever the stored value was.
    let flat = crate::projection::flatten_projection_spec(spec)?;
    let mut inclusions: Vec<&str> = Vec::new();
    let mut exclusions: Vec<&str> = Vec::new();
    let mut computed: Vec<(&str, &Bson)> = Vec::new();
    let mut id_handling: Option<i32> = None;

    // Any number or bool is a flag: nonzero includes, zero excludes.
    let is_flag = crate::projection::is_flag_value;
    let truthy = crate::projection::flag_truthy;
    for (key, value) in &flat {
        let key = key.as_str();
        if key == "_id" {
            if is_flag(value) && !truthy(value) {
                id_handling = Some(0);
            } else if is_flag(value) {
                id_handling = Some(1);
            } else {
                computed.push(("_id", value));
                id_handling = Some(1);
            }
            continue;
        }
        if is_flag(value) && truthy(value) {
            inclusions.push(key);
        } else if is_flag(value) {
            exclusions.push(key);
        } else {
            computed.push((key, value));
        }
    }

    let has_exclusion = !exclusions.is_empty();
    // `$meta` is the one expression an exclusion may hold: the excluded
    // document gains the metadata field, or nothing where there is none
    // (`textScore` with no text query is 40218; measured 8.2.11, 2026-10-24).
    let mut metas: Vec<(&str, &Bson)> = Vec::new();
    if has_exclusion
        && !computed.is_empty()
        && computed.iter().all(|(k, v)| *k != "_id" && is_metadata(v))
    {
        metas = std::mem::take(&mut computed);
    }
    // `{_id: 1}` on its own is an INCLUSION projection: mongod returns only
    // `_id` (measured 8.2.11, 2026-09-30). With nothing else included it fell
    // through to exclusion mode here, excluded nothing, and returned the whole
    // document. Beside an exclusion (`{_id: 1, a: 0}`) it stays an exclusion.
    let id_only_inclusion = id_handling == Some(1) && !has_exclusion;
    let has_inclusion = !inclusions.is_empty() || !computed.is_empty() || id_only_inclusion;
    if has_inclusion && has_exclusion {
        return Err(Fallback::Defer); // Python raises (mix of inclusion/exclusion)
    }

    if has_inclusion {
        let mut result = Document::new();
        // A computed `_id` is appended with the other computed fields, in
        // spec order, after the included ones (mongod 8.2.11; RM-1070).
        let id_computed = computed.iter().any(|(k, _)| *k == "_id");
        if id_handling != Some(0) && !id_computed {
            if let Some(id) = doc.get("_id") {
                result.insert("_id".to_string(), id.clone());
            }
        }
        if !inclusions.is_empty() {
            // DELEGATED to `find`'s projection, which already implements
            // mongod's rules for a dotted inclusion exactly: a parent that is a
            // document survives as `{}` when the leaf is absent
            // (`{$project: {"sub.k": 1}}` over `{sub: {}}` and over
            // `{sub: {j: 2}}` both give `sub: {}`), an array of documents is
            // pruned element-wise (`[{k: 1}, {}]`), an array of scalars becomes
            // `[]`, and a scalar / null / missing parent drops the field.
            // Measured 8.2.11 (2026-09-09) -- `$project` agrees with `find` on
            // every one of them.
            //
            // This loop used to re-implement the rule and only checked the
            // LEAF, so every surviving parent vanished. Mirrors the same
            // delegation in `aggregate._stage_project`.
            let mut spec = Document::new();
            for path in &inclusions {
                spec.insert((*path).to_string(), Bson::Int32(1));
            }
            spec.insert("_id".to_string(), Bson::Int32(0));
            let included = crate::projection::apply_projection(doc, &spec, None)?;
            for (k, v) in included {
                result.insert(k, v);
            }
        }
        let paths: Vec<&str> = computed.iter().map(|(path, _)| *path).collect();
        crate::projection::open_parents(&mut result, doc, &inclusions, &paths);
        for (key, expr) in computed {
            // MISSING (e.g. `$getField` on an absent field): mongod omits the
            // field rather than emitting null. A real `undefined` is written.
            let v = expressions::evaluate_field(doc, expr, vars)?;
            let parts: Vec<&str> = key.split('.').collect();
            add_field_at(&mut result, &parts, v.as_value());
        }
        return Ok(result);
    }

    let mut result = doc.clone();
    for path in exclusions {
        paths::unset_path(&mut result, path);
    }
    if id_handling == Some(0) {
        result.remove("_id");
    }
    for (key, expr) in metas {
        if let expressions::Field::Value(v) = expressions::evaluate_field(doc, expr, vars)? {
            paths::set_path(&mut result, key, v).map_err(|_| Fallback::Defer)?;
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_computed_field_nests_as_the_document_does() {
        // Measured 8.2.11, 2026-12-28.
        use bson::doc;
        let d = doc! {"s": 1, "r": [1, {"z": 1}], "rr": [[1, {"x": 2}], []], "e": []};
        let project = |spec: Document| project_one(&d, &spec, &Vars::new()).unwrap();
        let add = |spec: Document| add_fields_one(d.clone(), &spec, &Vars::new()).unwrap();
        for (spec, want) in [
            (doc! {"a.b": "$none"}, doc! {"a": {}}),
            (doc! {"s.b": "$none"}, doc! {"s": {}}),
            (doc! {"r.b": "$none"}, doc! {"r": [{}, {}]}),
            (doc! {"r.b": "$s"}, doc! {"r": [{"b": 1}, {"b": 1}]}),
            (doc! {"rr.b": "$s"}, doc! {"rr": [[{"b": 1}, {"b": 1}], []]}),
            (doc! {"e.b": "$s"}, doc! {"e": []}),
            (
                doc! {"r": {"b": "$s", "z": 1}},
                doc! {"r": [{"b": 1}, {"z": 1, "b": 1}]},
            ),
            // In the document's order, not the projection's.
            (
                doc! {"e": 1, "r.q": "$s"},
                doc! {"r": [{"q": 1}, {"q": 1}], "e": []},
            ),
        ] {
            assert_eq!(project(spec.clone()), want, "{spec}");
            let find = crate::projection::apply_projection(&d, &spec, None).unwrap();
            assert_eq!(find, want, "find {spec}");
        }
        assert_eq!(
            add(doc! {"a.b.c": "$none"}).get("a"),
            Some(&bson::bson!({"b": {}}))
        );
        assert_eq!(add(doc! {"s.b": "$none"}).get("s"), Some(&bson::bson!({})));
        assert_eq!(
            add(doc! {"r.z": "$none"}).get("r"),
            Some(&bson::bson!([{}, {}]))
        );
        assert_eq!(add(doc! {"z": "$none"}), d);
    }
    use bson::doc;

    fn run(docs: Vec<Document>, pipeline: Vec<Bson>) -> Vec<Document> {
        apply_pipeline(docs, &pipeline, &Vars::new(), None).expect("should not fall back")
    }

    /// A copy of the array for each of its elements would take minutes.
    #[test]
    fn an_unwind_takes_time_with_the_length_of_the_array() {
        let all: Vec<Bson> = (0..100_000).map(Bson::Int32).collect();
        let docs = vec![doc! {"_id": 1, "b": {"a": all}, "c": 2}];
        let out = run(
            docs,
            vec![Bson::Document(
                doc! {"$unwind": {"path": "$b.a", "includeArrayIndex": "i"}},
            )],
        );
        assert_eq!(out.len(), 100_000);
        assert_eq!(
            out[99_999],
            doc! {"_id": 1, "b": {"a": 99_999}, "c": 2, "i": 99_999i64}
        );
    }

    /// The `$sort` `explain` runs a window behind may be by a random value
    /// (measured 8.2.11, 2026-12-29).
    #[test]
    fn a_window_behind_its_sort_by_a_random_value() {
        let by = doc! { "s": { "$meta": "randVal" } };
        let _guard = window_sorts(vec![by.clone()]);
        let docs = (0..3).map(|i| doc! { "_id": i }).collect();
        let window = doc! { "sortBy": { "s": -1 }, "output": { "r": { "$sum": 1 } } };
        let pipeline = [
            doc! { "$limit": 3 },
            doc! { "$sort": by },
            doc! { "$_internalSetWindowFields": window },
        ];
        let out = run(docs, pipeline.into_iter().map(Bson::Document).collect());
        assert_eq!(out.len(), 3);
        assert!(out.iter().all(|d| d.get_i32("r") == Ok(3)));
    }

    /// A `$setWindowFields` takes its documents in the order of the
    /// `$sort` mongod runs it behind, whose `std::sort` reorders ties, not
    /// in the order they came: what `$sort` on the same key gives (RM-527).
    /// Behind an `$unwind` mongod runs that sort before it, so each
    /// document's unwound copies stay together in that order (RM-640).
    #[test]
    fn a_window_takes_ties_in_its_sorts_order() {
        let docs: Vec<Document> = (0..40).map(|i| doc! {"_id": i, "k": i % 3}).collect();
        let ids = |out: Vec<Document>| -> Vec<i32> {
            out.iter().map(|d| d.get_i32("_id").unwrap()).collect()
        };
        let sorted = ids(run(docs.clone(), vec![bson::bson!({"$sort": {"k": 1}})]));
        let window = ids(run(
            docs.clone(),
            vec![bson::bson!({"$setWindowFields": {
                "sortBy": {"k": 1},
                "output": {"r": {"$documentNumber": {}}},
            }})],
        ));
        assert_eq!(window, sorted);
        // `std::sort` does reorder these ties, or the test proves nothing.
        let read: Vec<i32> = (0..40).filter(|i| i % 3 == 0).collect();
        assert_ne!(&window[..read.len()], read.as_slice());

        let unwound = ids(run(
            docs.iter()
                .map(|d| {
                    let mut d = d.clone();
                    d.insert("a", vec![Bson::Int32(1), Bson::Int32(2)]);
                    d
                })
                .collect(),
            vec![
                bson::bson!({"$unwind": "$a"}),
                bson::bson!({"$setWindowFields": {
                    "sortBy": {"k": 1},
                    "output": {"r": {"$documentNumber": {}}},
                }}),
            ],
        ));
        // mongod sorts the documents the `$unwind` takes, each then
        // unwound in place.
        let expected: Vec<i32> = sorted.iter().flat_map(|&i| [i, i]).collect();
        assert_eq!(unwound, expected);
    }

    /// The key of the `$sort` mongod runs a `$setWindowFields` behind: a
    /// computed partition first, a missing one null, then the `sortBy`
    /// (RM-520).
    #[test]
    fn a_sort_key_takes_a_computed_partition_first() {
        let docs = vec![doc! {"_id": 1, "n": 3}, doc! {"_id": 2}];
        let out = run(
            docs,
            vec![bson::bson!({"$_secantusSortKey": {
                "into": "k",
                "by": {"_id": 1},
                "partitionBy": {"$add": ["$n", 1]},
            }})],
        );
        assert_eq!(
            out[0].get_array("k").unwrap(),
            &vec![Bson::Int32(4), Bson::Int32(1)]
        );
        assert_eq!(
            out[1].get_array("k").unwrap(),
            &vec![Bson::Null, Bson::Int32(2)]
        );
        // The partition's field comes off again.
        assert!(out
            .iter()
            .all(|d| !d.keys().any(|k| k.starts_with("__secantus"))));
    }

    /// A stage `$_secantusCarry` runs makes new documents and the fields it
    /// names go on each one from the document it was made from, as mongod's
    /// metadata does through a `$replaceRoot` (RM-520).
    #[test]
    fn a_carried_replace_root_keeps_the_named_fields() {
        let docs = vec![
            doc! {"_id": 1, "a": {"x": 1}, "h": [7]},
            doc! {"_id": 2, "a": {"x": 2}},
        ];
        let out = run(
            docs,
            vec![bson::bson!({"$_secantusCarry": {
                "stage": {"$replaceRoot": {"newRoot": "$a"}},
                "fields": ["h"],
            }})],
        );
        assert_eq!(out, vec![doc! {"x": 1, "h": [7]}, doc! {"x": 2}]);
    }

    #[test]
    fn a_leading_sort_of_one_counts_every_key_its_read_sorted() {
        // mongod 8.2.11, `[{$match: {z: 0}}, {$sort: {y: 1}}, {$limit: k}]`
        // over six matching documents: `totalKeysSorted` 6 for k of 1 and 2
        // alike, the query layer's sorter seeing each document its plan
        // read, though the pipeline is handed only the k it kept (RM-468).
        let input: Vec<Document> = (0..6).map(|n| doc! {"_id": n, "y": n % 3}).collect();
        for k in [1_i64, 2] {
            let kept: Vec<Document> = input[..k as usize].to_vec();
            let _guard = leading_sort(true, false).with_input(Some(input.clone()));
            let (_, report) = memlimit::captured(|| {
                run(
                    kept,
                    vec![
                        Bson::Document(doc! {"$sort": {"y": 1}}),
                        Bson::Document(doc! {"$limit": k}),
                    ],
                )
            });
            assert_eq!(report.keys_sorted, 6, "limit {k}");
        }
    }

    #[test]
    fn a_sort_after_documents_counts_the_documents_an_expression_built() {
        // `$documents` is an array of expression objects `$unwind`ed and
        // made the root: each document is the storage its expression object
        // built, whatever its BSON (mongod 8.2.11, `totalDataSizeSortedBytes
        // Estimate` of `[{$documents: ...}, {$sort: {a: 1}}]`, RM-539).
        let sorted = |docs: Bson| {
            let pipeline = vec![
                Bson::Document(doc! {"$addFields": {"_tempDocumentsField": docs}}),
                Bson::Document(doc! {"$unwind": "$_tempDocumentsField"}),
                Bson::Document(doc! {"$replaceRoot": {"newRoot": "$_tempDocumentsField"}}),
                Bson::Document(doc! {"$sort": {"a": 1}}),
            ];
            memlimit::captured(|| run(vec![Document::new()], pipeline))
                .1
                .sort_total_data_size
        };
        assert_eq!(sorted(bson::bson!([{"a": 1, "b": 3}, {"a": 2}])), 490);
        assert_eq!(sorted(bson::bson!([{"b": 1}])), 245);
        assert_eq!(sorted(bson::bson!([{"a": 1, "b": 2, "c": 3, "d": 4}])), 373);
        assert_eq!(sorted(bson::bson!([{"a": 1, "s": {"x": 1}}])), 482);
        assert_eq!(sorted(bson::bson!([{"a": 1, "s": [1, 2]}])), 317);
        assert_eq!(sorted(bson::bson!([{"a": 1, "s": "x".repeat(40)}])), 309);
        let deep = bson::bson!([{"a": 2, "s": {"x": "y", "t": [1, {"q": 2}]}, "e": [], "n": null}]);
        assert_eq!(sorted(deep), 959);
    }

    #[test]
    fn a_sort_counts_the_root_a_wrapping_document_holds() {
        // `{$replaceRoot: {newRoot: {docs: "$$ROOT"}}}` builds a document
        // whose one field points at the input's own storage, which it then
        // holds (mongod 8.2.11: `totalDataSizeSortedBytesEstimate` 2220 for
        // six `{_id, x}` documents sorted on `docs.x`, RM-893).
        let docs: Vec<Document> = (1..=6).map(|n| doc! {"_id": n, "x": n}).collect();
        let pipeline = vec![
            Bson::Document(doc! {"$replaceRoot": {"newRoot": {"docs": "$$ROOT"}}}),
            Bson::Document(doc! {"$sort": {"docs.x": 1}}),
        ];
        let sorted = memlimit::captured(|| run(docs, pipeline))
            .1
            .sort_total_data_size;
        assert_eq!(sorted, 2220);
    }

    /// What this build's document metadata is smaller by than the 255 bytes
    /// of the macOS and Linux figures below (8 on Windows, RM-10036).
    fn metadata_saved() -> i64 {
        255 - memlimit::SORT_KEY_METADATA as i64
    }

    #[test]
    fn a_wrapped_root_holds_the_sort_key_the_query_attached() {
        // A `$rank` after the wrap reads the sort key, which mongod's query
        // layer then attaches to every scanned document (an empty pattern's
        // key with no sort ahead), and the wrapped root holds it (mongod
        // 8.2.11: the window's `$sort` 5712 for six `{_id, x}` documents,
        // RM-893; behind a leading `$sort`, which the command layer runs,
        // `tests/backlog/test_rm_found_2026_11_29_rm830.py`).
        let docs: Vec<Document> = (1..=6).map(|n| doc! {"_id": n, "x": n}).collect();
        let wrap = doc! {"$replaceRoot": {"newRoot": {"docs": "$$ROOT"}}};
        let rank =
            doc! {"$setWindowFields": {"sortBy": {"order": 1}, "output": {"r": {"$rank": {}}}}};
        let sorted = |pipeline: Vec<Document>| {
            let pipeline = pipeline.into_iter().map(Bson::Document).collect();
            memlimit::captured(|| run(docs.clone(), pipeline))
                .1
                .sort_total_data_size
        };
        // Each document carries its metadata twice, 8 bytes smaller on
        // Windows (RM-10036).
        assert_eq!(sorted(vec![wrap, rank]), 5712 - 12 * metadata_saved());
    }

    #[test]
    fn a_new_root_copies_the_metadata_of_the_root_it_wraps() {
        // `ReplaceRootTransformation` copies the input's metadata onto the
        // new root, so each wrap level holds the sort key the query
        // attached once more, and the rank holds one (mongod 8.2.11,
        // RM-10005): an internal window's `maxTotalMemoryUsageBytes` over
        // three `{_id, x}` documents behind no `$sort`, 2352 behind one
        // wrap and 3448 behind two. (Behind a `$sort` the command layer
        // writes the key; `tests/backlog/test_rm_found_2026_12_13_rm1100.py`.)
        let docs: Vec<Document> = (1..=3).map(|n| doc! {"_id": n, "x": n}).collect();
        let wrap = doc! {"$replaceRoot": {"newRoot": {"docs": "$$ROOT"}}};
        let window = doc! {"$_internalSetWindowFields":
        {"sortBy": {"order": 1}, "output": {"r": {"$rank": {}}}}};
        let memory = |pipeline: Vec<Document>| {
            let pipeline = pipeline.into_iter().map(Bson::Document).collect();
            memlimit::captured(|| run(docs.clone(), pipeline)).1.windows[0].max_total_memory
        };
        // The figures are macOS mongod's, whose `$rank` holds 344 bytes; a
        // build for Linux counts its own layout's rank (376).
        let layout = (memlimit::LAYOUT.rank - 344) as i64;
        let saved = metadata_saved();
        assert_eq!(
            memory(vec![wrap.clone(), window.clone()]),
            2352 + layout - 4 * saved
        );
        assert_eq!(
            memory(vec![wrap.clone(), wrap, window]),
            3448 + layout - 6 * saved
        );
    }

    #[test]
    fn a_stage_fused_behind_a_window_keeps_the_storage_a_group_holds() {
        // The window streams the per-document stages behind it, which used to
        // drop the storages: a `$group` taking the wrapped root `$first` then
        // held none of the metadata it carries (RM-830). The pipeline
        // mongod desugars a `$rankFusion` input into, with and without the
        // `$addFields` that sets the score.
        let docs: Vec<Document> = (1..=6).map(|n| doc! {"_id": n, "x": n}).collect();
        let wrap = doc! {"$replaceRoot": {"newRoot": {"docs": "$$ROOT"}}};
        let window = doc! {"$_internalSetWindowFields":
        {"sortBy": {"order": 1}, "output": {"a_rank": {"$rank": {}}}}};
        let score = doc! {"$addFields": {"a_score": {"$divide": [1, {"$add": ["$a_rank", 60]}]}}};
        let group = doc! {"$group": {"_id": "$docs._id", "docs": {"$first": "$docs"}}};
        let held = |pipeline: Vec<Document>| {
            let pipeline = pipeline.into_iter().map(Bson::Document).collect();
            memlimit::captured(|| run(docs.clone(), pipeline)).1.groups[0]
                .max_accumulator_memory
                .clone()
        };
        let plain = held(vec![wrap.clone(), window.clone(), group.clone()]);
        assert_eq!(held(vec![wrap, window, score, group]), plain);
    }

    #[test]
    fn a_projection_that_computes_a_field_builds_each_document() {
        // `InclusionNode` builds a document with a computed field in a
        // `MutableDocument`, which a plain inclusion (copied from its BSON)
        // is not (measured 8.2.11, RM-1099: a `$sort` behind either, 404
        // and 516 for one `{_id, x}`).
        let docs = vec![doc! {"_id": 1, "x": 1}];
        let sort = doc! {"$sort": {"y": 1}};
        let sorted = |project: Document| {
            let pipeline = vec![Bson::Document(project), Bson::Document(sort.clone())];
            memlimit::captured(|| run(docs.clone(), pipeline))
                .1
                .sort_total_data_size
        };
        let plain = sorted(doc! {"$project": {"x": 1}});
        let computed = sorted(doc! {"$project": {"x": 1, "y": {"$literal": 1}}});
        assert!(computed > plain);
    }

    #[test]
    fn a_root_a_projection_holds_carries_no_metadata() {
        // The output document takes the input's metadata; the `$$ROOT` a
        // computed field holds does not count it (RM-1099, 8.2.11: a
        // `$project: {docs: "$$ROOT"}` ahead of a rank holds the input
        // storage less the key the query attached).
        let docs = vec![doc! {"_id": 1, "x": 1}];
        let window = doc! {"$_internalSetWindowFields":
        {"sortBy": {"order": 1}, "output": {"r": {"$rank": {}}}}};
        let memory = |project: Document| {
            let pipeline = vec![Bson::Document(project), Bson::Document(window.clone())];
            memlimit::captured(|| run(docs.clone(), pipeline)).1.windows[0].max_total_memory
        };
        let layout = (memlimit::LAYOUT.rank - 344) as i64;
        let layout = layout - metadata_saved();
        assert_eq!(memory(doc! {"$project": {"docs": "$$ROOT"}}), 1185 + layout);
        assert_eq!(memory(doc! {"$addFields": {"y": 1}}), 948 + layout);
    }

    #[test]
    fn an_added_field_set_to_root_holds_the_sort_key_the_query_attached() {
        // mongod 8.2.11 (RM-1099): one `{_id: 1, x: 1}`, `$addFields:
        // {docs: "$$ROOT"}` ahead of a rank, the window's `$sort` 968, 311
        // bytes of it the key the query attached, which the field holds.
        let docs = vec![doc! {"_id": 1, "x": 1}];
        let rank =
            doc! {"$setWindowFields": {"sortBy": {"order": 1}, "output": {"r": {"$rank": {}}}}};
        let sorted = |first: Document| {
            let pipeline = vec![Bson::Document(first), Bson::Document(rank.clone())];
            memlimit::captured(|| run(docs.clone(), pipeline))
                .1
                .sort_total_data_size
        };
        assert_eq!(
            sorted(doc! {"$addFields": {"docs": "$$ROOT"}}),
            968 - 2 * metadata_saved()
        );
    }

    #[test]
    fn a_sort_takes_the_limit_mongod_pushes_into_it() {
        // `extractLimitForPushdown`: past `$skip`s, which add to it, and
        // stages that pass each document on; the least of the limits (RM-399).
        let stages = |v: Vec<Document>| v.into_iter().map(Bson::Document).collect::<Vec<_>>();
        let pushed = |v: Vec<Document>| limit_for_pushdown(&stages(v));
        assert_eq!(pushed(vec![doc! {"$limit": 50}]), Some(50));
        assert_eq!(
            pushed(vec![doc! {"$addFields": {"z": 1}}, doc! {"$limit": 50}]),
            Some(50)
        );
        assert_eq!(
            pushed(vec![
                doc! {"$skip": 10},
                doc! {"$project": {"s": 0}},
                doc! {"$limit": 40}
            ]),
            Some(50)
        );
        assert_eq!(
            pushed(vec![
                doc! {"$limit": 9},
                doc! {"$set": {"z": 1}},
                doc! {"$limit": 3}
            ]),
            Some(3)
        );
        // From behind an `$unwind` that keeps every document, or several,
        // but only right behind it (RM-903).
        let keeps =
            |path: &str| doc! {"$unwind": {"path": path, "preserveNullAndEmptyArrays": true}};
        let limit = |n: i32| doc! {"$limit": n};
        for (after, want) in [
            (vec![keeps("$a"), limit(50)], Some(50)),
            (vec![keeps("$a"), keeps("$b"), limit(50)], Some(50)),
            (
                vec![keeps("$a"), limit(50), keeps("$b"), limit(20)],
                Some(20),
            ),
            (vec![limit(20), keeps("$a"), limit(50)], Some(20)),
            (
                vec![doc! {"$skip": 7}, limit(80), keeps("$a"), limit(50)],
                Some(57),
            ),
            (
                vec![doc! {"$set": {"z": 1}}, keeps("$a"), limit(50)],
                Some(50),
            ),
            (vec![keeps("$a"), doc! {"$skip": 7}, limit(50)], None),
            (vec![keeps("$a"), doc! {"$set": {"z": 1}}, limit(50)], None),
            (
                vec![keeps("$a"), limit(50), doc! {"$set": {"z": 1}}, limit(20)],
                Some(50),
            ),
            (vec![doc! {"$unwind": "$a"}, limit(50)], None),
            (vec![keeps("$a"), doc! {"$unwind": "$a"}, limit(50)], None),
            (
                vec![
                    doc! {"$lookup": {"from": "o", "localField": "a", "foreignField": "b", "as": "x"}},
                    keeps("$x"),
                    limit(5),
                ],
                None,
            ),
        ] {
            assert_eq!(pushed(after.clone()), want, "{after:?}");
        }
        // A stage that can change how many documents pass stops it.
        assert_eq!(
            pushed(vec![doc! {"$match": {"z": 1}}, doc! {"$limit": 5}]),
            None
        );
        assert_eq!(
            pushed(vec![
                doc! {"$lookup": {"from": "o", "localField": "a", "foreignField": "b", "as": "x"}},
                doc! {"$unwind": "$x"},
                doc! {"$limit": 5}
            ]),
            None
        );
        assert_eq!(
            pushed(vec![doc! {"$group": {"_id": null}}, doc! {"$limit": 5}]),
            None
        );
    }

    #[test]
    fn match_limit_skip_count() {
        let docs = vec![doc! {"a": 1}, doc! {"a": 2}, doc! {"a": 3}, doc! {"a": 4}];
        assert_eq!(
            run(
                docs.clone(),
                vec![bson::bson!({"$match": {"a": {"$gt": 1}}})]
            ),
            vec![doc! {"a": 2}, doc! {"a": 3}, doc! {"a": 4}]
        );
        assert_eq!(run(docs.clone(), vec![bson::bson!({"$limit": 2})]).len(), 2);
        assert_eq!(
            run(docs.clone(), vec![bson::bson!({"$skip": 3})]),
            vec![doc! {"a": 4}]
        );
        assert_eq!(
            run(docs, vec![bson::bson!({"$count": "n"})]),
            vec![doc! {"n": 4i32}]
        );
    }

    #[test]
    fn project_add_unset() {
        assert_eq!(
            run(
                vec![doc! {"_id": 1, "a": 2, "b": 3}],
                vec![bson::bson!({"$project": {"a": 1}})]
            ),
            vec![doc! {"_id": 1, "a": 2}]
        );
        assert_eq!(
            run(
                vec![doc! {"a": 5}],
                vec![bson::bson!({"$addFields": {"b": {"$add": ["$a", 1]}}})]
            ),
            vec![doc! {"a": 5, "b": 6}]
        );
        assert_eq!(
            run(
                vec![doc! {"a": 1, "b": 2}],
                vec![bson::bson!({"$unset": "b"})]
            ),
            vec![doc! {"a": 1}]
        );
    }

    #[test]
    fn replace_root_and_chain() {
        assert_eq!(
            run(
                vec![doc! {"x": {"y": 1}}],
                vec![bson::bson!({"$replaceRoot": {"newRoot": "$x"}})]
            ),
            vec![doc! {"y": 1}]
        );
        // chained: $match then $project
        let out = run(
            vec![doc! {"_id": 1, "v": 10}, doc! {"_id": 2, "v": 20}],
            vec![
                bson::bson!({"$match": {"v": {"$gte": 15}}}),
                bson::bson!({"$project": {"v": 1, "_id": 0}}),
            ],
        );
        assert_eq!(out, vec![doc! {"v": 20}]);
    }

    #[test]
    fn unported_stage_defers() {
        // $sample is non-deterministic -> always defers to Python.
        assert!(apply_pipeline(
            vec![doc! {"a": 1}],
            &[bson::bson!({"$sample": {"size": 1}})],
            &Vars::new(),
            None
        )
        .is_err());
    }

    #[test]
    fn sort_cross_type_and_direction() {
        let docs = vec![doc! {"a": 3}, doc! {"a": 1}, doc! {"a": 2}];
        assert_eq!(
            run(docs.clone(), vec![bson::bson!({"$sort": {"a": 1}})]),
            vec![doc! {"a": 1}, doc! {"a": 2}, doc! {"a": 3}]
        );
        assert_eq!(
            run(docs, vec![bson::bson!({"$sort": {"a": -1}})]),
            vec![doc! {"a": 3}, doc! {"a": 2}, doc! {"a": 1}]
        );
    }

    #[test]
    fn unwind_basic_and_index() {
        assert_eq!(
            run(
                vec![doc! {"_id": 1, "t": [10, 20]}],
                vec![bson::bson!({"$unwind": "$t"})]
            ),
            vec![doc! {"_id": 1, "t": 10}, doc! {"_id": 1, "t": 20}]
        );
        // empty array drops the doc unless preserveNullAndEmptyArrays
        assert_eq!(
            run(
                vec![doc! {"_id": 1, "t": []}],
                vec![bson::bson!({"$unwind": "$t"})]
            ),
            Vec::<Document>::new()
        );
        assert_eq!(
            run(
                vec![doc! {"_id": 1, "t": [9]}],
                vec![bson::bson!({"$unwind": {"path": "$t", "includeArrayIndex": "i"}})]
            ),
            vec![doc! {"_id": 1, "t": 9, "i": 0i64}]
        );
    }
}

#[cfg(test)]
mod redact_tests {
    use super::*;
    use bson::doc;

    fn run(spec: Bson, doc_in: Document) -> R<Vec<Document>> {
        redact_stage(&spec, vec![doc_in], &Vars::new())
    }

    /// The bug this whole slice exists for: a STORED string must not be
    /// mistaken for the `$$KEEP` decision.
    #[test]
    fn a_stored_string_cannot_impersonate_a_decision() {
        let d = doc! {"_id": 1, "tag": "$$KEEP", "secret": "s"};
        assert!(run(Bson::String("$tag".into()), d).is_err());
        // The real variable still works.
        let d = doc! {"_id": 1};
        assert_eq!(
            run(Bson::String("$$KEEP".into()), d.clone()).unwrap(),
            vec![d]
        );
    }

    #[test]
    fn descend_recurses_into_nested_arrays() {
        let spec: Bson = bson::from_document(doc! {
            "$cond": [{"$lte": [{"$ifNull": ["$lvl", 0]}, 3]}, "$$DESCEND", "$$PRUNE"]
        })
        .unwrap();
        let d = doc! {"_id": 1, "lvl": 1, "n": [[{"lvl": 9, "x": 1}], {"lvl": 1, "y": 2}]};
        // The level-9 sub-doc is pruned; its (now empty) inner array remains.
        assert_eq!(
            run(spec, d).unwrap(),
            vec![doc! {"_id": 1, "lvl": 1, "n": [[], {"lvl": 1, "y": 2}]}]
        );
    }

    #[test]
    fn the_decision_names_are_undefined_outside_redact() {
        // Not bound globally: evaluating them without the redact bindings defers.
        let r = expressions::evaluate(&doc! {}, &Bson::String("$$KEEP".into()), &Vars::new());
        assert!(r.is_err());
    }

    /// mongod's compact `Value::toString`, which is NOT the shell rendering.
    #[test]
    fn the_17053_value_rendering_is_mongods_compact_form() {
        assert_eq!(render_value_compact(&Bson::Int32(5)), "5");
        assert_eq!(render_value_compact(&Bson::String("x".into())), "\"x\"");
        assert_eq!(render_value_compact(&Bson::Boolean(true)), "true");
        assert_eq!(render_value_compact(&Bson::Null), "null");
        // No inner spaces, unlike `argtypes::render_stage_value`.
        assert_eq!(
            render_value_compact(&Bson::Document(doc! {"k": 1, "j": "s"})),
            "{k: 1, j: \"s\"}"
        );
        assert_eq!(
            render_value_compact(&Bson::Array(vec![Bson::Int32(1), Bson::String("a".into())])),
            "[1, \"a\"]"
        );
        // A bare ObjectId, and a date with exactly three fractional digits.
        let oid = bson::oid::ObjectId::parse_str("64b7f9a2c1d2e3f4a5b6c7d8").unwrap();
        assert_eq!(
            render_value_compact(&Bson::ObjectId(oid)),
            "64b7f9a2c1d2e3f4a5b6c7d8"
        );
        let dt = bson::DateTime::from_millis(1_767_323_045_000);
        assert_eq!(
            render_value_compact(&Bson::DateTime(dt)),
            "2026-01-02T03:04:05.000Z"
        );
    }

    #[test]
    fn the_runtime_error_names_mongods_code_and_value() {
        let stages = vec![Bson::Document(doc! {"$redact": 5})];
        let (code, msg) = redact_runtime_error(&[doc! {"_id": 1}], &stages, &Vars::new(), None)
            .expect("expected a named error");
        assert_eq!(code, 17053);
        assert!(msg.ends_with("but returned 5"), "{msg}");
        // A well-formed $redact names nothing.
        let ok = vec![Bson::Document(doc! {"$redact": "$$KEEP"})];
        assert!(redact_runtime_error(&[doc! {"_id": 1}], &ok, &Vars::new(), None).is_none());
    }

    /// Each message here was copied from mongod 8.2.11 (2026-08-31), not
    /// written from the docs. The Rust server answered a generic `2 BadValue`
    /// for all three before this.
    /// The gate decides whether the caller clones every input document, on the
    /// SUCCESS path as well as the failure one -- so a `$project` that cannot
    /// fail this way must NOT open it.
    #[test]
    fn may_name_runtime_error_stays_off_the_common_path() {
        let plain_project = vec![Bson::Document(doc! {"$project": {"a": 1}})];
        assert!(!may_name_runtime_error(&plain_project));

        let switch_with_default = vec![Bson::Document(doc! {"$project": {
            "v": {"$switch": {"branches": [{"case": true, "then": 1}], "default": 0}}
        }})];
        assert!(!may_name_runtime_error(&switch_with_default));

        let bucket_with_default = vec![Bson::Document(
            doc! {"$bucket": {"groupBy": "$n", "boundaries": [0, 10], "default": "x"}},
        )];
        assert!(!may_name_runtime_error(&bucket_with_default));

        // ... and it must open for the shapes that can.
        let switch_no_default = vec![Bson::Document(doc! {"$project": {
            "v": {"$switch": {"branches": [{"case": true, "then": 1}]}}
        }})];
        assert!(may_name_runtime_error(&switch_no_default));

        // Nested inside another expression, not just at the top level.
        let nested = vec![Bson::Document(doc! {"$addFields": {
            "v": {"$add": [1, {"$switch": {"branches": [{"case": true, "then": 1}]}}]}
        }})];
        assert!(may_name_runtime_error(&nested));

        let bucket_no_default = vec![Bson::Document(
            doc! {"$bucket": {"groupBy": "$n", "boundaries": [0, 10]}},
        )];
        assert!(may_name_runtime_error(&bucket_no_default));

        for stage in ["$redact", "$densify"] {
            let s = vec![Bson::Document(doc! {stage: {}})];
            assert!(may_name_runtime_error(&s), "{stage} should open the gate");
        }
    }

    /// mongod's exact sentence, kept on one line so it reads as what it is.
    const NO_MATCHING_BRANCH_MESSAGE: &str =
        "$switch could not find a matching branch for an input, and no default was specified.";

    #[test]
    fn runtime_error_names_densify_bucket_and_switch() {
        let vars = Document::new();

        // $densify over a string field.
        let stages = vec![Bson::Document(
            doc! {"$densify": {"field": "s", "range": {"step": 1, "bounds": "full"}}},
        )];
        let (code, msg, _folded) = runtime_error(
            &[doc! {"_id": 1, "s": "x"}],
            &stages,
            &Vars::from(&vars),
            None,
        )
        .expect("densify should be named");
        assert_eq!(code, 5733201);
        assert_eq!(msg, "Densify field type must be numeric or a date");
        // A numeric field is fine, and names nothing.
        assert!(runtime_error(
            &[doc! {"_id": 1, "s": 1}],
            &stages,
            &Vars::from(&vars),
            None
        )
        .is_none());

        // $bucket with a value outside every boundary and no default. mongod
        // implements $bucket over $switch, so it reports the $switch sentence,
        // in the classic engine under its code.
        let stages = vec![Bson::Document(
            doc! {"$bucket": {"groupBy": "$n", "boundaries": [0, 10]}},
        )];
        let (code, msg, _folded) = runtime_error(
            &[doc! {"_id": 1, "n": 99}],
            &stages,
            &Vars::from(&vars),
            None,
        )
        .expect("bucket should be named");
        assert_eq!(code, 40066);
        assert_eq!(msg, NO_MATCHING_BRANCH_MESSAGE);
        // In range, so nothing to name.
        assert!(runtime_error(
            &[doc! {"_id": 1, "n": 5}],
            &stages,
            &Vars::from(&vars),
            None
        )
        .is_none());
        // An explicit default absorbs it.
        let with_default = vec![Bson::Document(
            doc! {"$bucket": {"groupBy": "$n", "boundaries": [0, 10], "default": "other"}},
        )];
        assert!(runtime_error(
            &[doc! {"_id": 1, "n": 99}],
            &with_default,
            &Vars::from(&vars),
            None
        )
        .is_none());

        // $switch inside a projection, no branch matching and no default.
        let stages = vec![Bson::Document(doc! {"$project": {
            "v": {"$switch": {"branches": [{"case": {"$eq": ["$n", 99]}, "then": 1}]}}
        }})];
        let (code, msg, _folded) = runtime_error(
            &[doc! {"_id": 1, "n": 1}],
            &stages,
            &Vars::from(&vars),
            None,
        )
        .expect("switch should be named");
        assert_eq!(code, 40066);
        assert_eq!(msg, NO_MATCHING_BRANCH_MESSAGE);
        // A default means there is nothing to name.
        let defaulted = vec![Bson::Document(doc! {"$project": {
            "v": {"$switch": {
                "branches": [{"case": {"$eq": ["$n", 99]}, "then": 1}], "default": 0
            }}
        }})];
        assert!(runtime_error(
            &[doc! {"_id": 1, "n": 1}],
            &defaulted,
            &Vars::from(&vars),
            None
        )
        .is_none());
    }
}

#[cfg(test)]
mod project_id_only_tests {
    use super::*;
    use bson::{bson, doc};

    fn project(spec: Bson) -> Document {
        let docs = vec![doc! {"_id": 1, "v": true, "w": 2}];
        apply_pipeline(docs, &[bson!({"$project": spec})], &Vars::new(), None)
            .unwrap()
            .remove(0)
    }

    /// A computed `_id` follows the included fields, in spec order (RM-1070).
    #[test]
    fn a_computed_id_follows_the_included_fields() {
        let keys = |spec: Bson| project(spec).keys().cloned().collect::<Vec<_>>();
        assert_eq!(
            keys(Bson::Document(doc! {"_id": "$w", "v": 1})),
            ["v", "_id"]
        );
        assert_eq!(
            keys(Bson::Document(doc! {"b": "$w", "_id": "$w"})),
            ["b", "_id"]
        );
    }

    /// mongod 8.2.11 (2026-09-30).
    #[test]
    fn id_alone_is_an_inclusion_projection() {
        assert_eq!(project(bson!({"_id": 1})), doc! {"_id": 1});
        assert_eq!(project(bson!({"_id": true})), doc! {"_id": 1});
        assert_eq!(project(bson!({"_id": 1, "v": 0})), doc! {"_id": 1, "w": 2});
        assert_eq!(project(bson!({"_id": 0, "w": 1})), doc! {"w": 2});
    }
}

#[cfg(test)]
mod exclusion_paths_tests {
    use super::exclusion_paths;
    use bson::doc;

    #[test]
    fn an_exclusion_is_flattened_and_anything_else_is_not_one() {
        assert_eq!(
            exclusion_paths(&doc! {"b": 0, "e": {"z": {"k": false}}, "x.y": 0.0}),
            Some(vec!["b".into(), "e.z.k".into(), "x.y".into()])
        );
        assert_eq!(exclusion_paths(&doc! {"_id": 0}), Some(vec!["_id".into()]));
        assert_eq!(exclusion_paths(&doc! {"_id": 0, "a": 1}), None);
        assert_eq!(exclusion_paths(&doc! {"a": {"$slice": 1}}), None);
        assert_eq!(exclusion_paths(&doc! {"a": "$b"}), None);
        assert_eq!(exclusion_paths(&doc! {}), None);
    }
}
