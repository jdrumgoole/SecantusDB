//! A pipeline over an input too large to hold, run as mongod runs its own:
//! each stage pulls a few documents at a time from the one ahead of it, and a
//! blocking one holds what its memory budget allows and spills the rest.
//!
//! A pipeline starts in the readers that hold its whole input
//! ([`crate::agg_stream`], [`crate::aggregate`]), which work out from it
//! every count mongod reports of the run, and comes here once it has read
//! [`LARGE`](crate::explain::stream::LARGE) bytes: the documents read so far, and the read that goes on.

use std::collections::{BTreeSet, VecDeque};
use std::ops::Range;

use crate::agg_write::Writer;
use bson::{Bson, Document};
use secantus_core::aggregate as engine;
use secantus_core::aggregate::Slices;
use secantus_core::collation::Collation;
use secantus_core::docstore::Stored;
use secantus_core::fallback::Fallback;
use secantus_core::pulled::{
    BucketAuto, Bucketing, Buckets, Grouping, Groups, Row, Sort, Sorting, WindowSort, Windowed,
};
use secantus_core::sorter::{Sorted, Sorter};
use secantus_core::vars::Vars;

use crate::cursors::{StreamCursor, StreamedBatch};
use crate::explain::stream::{projects_once, Projected, Stream};
use crate::storage::Storage;
use crate::union_reads::{Ahead, Examined};
use crate::CommandError;

type R<T> = Result<T, CommandError>;

/// How many bytes of documents pass from one stage to the next at a time.
const CHUNK: usize = 1 << 20;

/// What the documents a stage makes of one chunk may come to before it is
/// given fewer (an `$unwind`, a `$lookup`).
const MADE_AT_ONCE: usize = 4 << 20;

/// What a pipeline runs as, whichever batch asks.
#[derive(Clone)]
pub(crate) struct Env {
    pub db: String,
    pub coll: String,
    /// The namespace its errors name.
    pub ns: String,
    pub vars: Vars,
    pub collation: Option<Collation>,
    pub command: Document,
    pub budgets: secantus_core::memlimit::Budgets,
    /// What the pipelines of the `$facet` it is one of read together.
    pub facet: Option<Reads>,
}

/// The top-level fields read of each document; `None`: all of them.
pub(crate) type Reads = Option<BTreeSet<String>>;

/// The documents ahead of the pipeline's first stage, some at a time; `None`
/// once there are no more.
pub(crate) type Source<'a> = &'a mut dyn FnMut(&dyn Storage) -> R<Option<Vec<Vec<u8>>>>;

/// Documents on their way from one stage to the next.
#[derive(Clone)]
enum Chunk {
    /// As they were read, or as a sort took them.
    Raw(Vec<Vec<u8>>),
    /// Each with its storage, when the stages that made them kept it.
    Docs(Vec<Document>, Option<Vec<Stored>>),
}

/// Some of the pipeline's stages, run together.
struct Op {
    /// Their places in [`Pipe::stages`].
    at: Range<usize>,
    /// The slot-based engine runs them.
    sbe: bool,
    /// The top-level fields the pipeline reads from here on of a document it
    /// takes; `None`: all.
    reads: Option<BTreeSet<String>>,
    kind: Kind,
}

enum Kind {
    /// Stages that take a document at a time and need no other.
    Each {
        /// How many documents of [`Self::Each::held`] the next run takes,
        /// when a stage makes several of one.
        take: Option<usize>,
        held: VecDeque<Document>,
        /// What is left of a document the stages make too many of to hold,
        /// each with the place of the stage that takes it next.
        parts: Vec<(Parts, usize)>,
        /// A sort after them counts the storage they leave.
        keep: bool,
    },
    /// A `$skip` or a `$limit`.
    Page {
        skip: usize,
        limit: Option<usize>,
    },
    /// A stage that takes its whole input before it gives its first
    /// document.
    Blocking {
        /// What the query layer does for a leading `$sort` or window.
        leading: Option<(bool, bool)>,
        /// What runs below a leading `$sort` in the query layer's plan.
        project: Option<Projected>,
        /// A sort after it counts the storage it leaves.
        keep: bool,
        made: Option<Made>,
    },
    /// A `$unionWith`: the documents it is given, then those of its own
    /// pipeline.
    Union {
        opened: Option<Union>,
        /// What it examined, until a stage behind closes it
        /// ([`crate::union_reads`]).
        examined: Examined,
        end: End,
    },
    Facet {
        done: bool,
    },
}

/// Whether what a `$unionWith` examined is counted.
#[derive(Clone, Copy, PartialEq, Eq)]
enum End {
    /// Not until it runs out.
    Open,
    /// It ran out, which counted it.
    Counted,
    /// It is counted apart from the run ([`Pipe::unions_counted`]), which
    /// does not say that it ran out.
    Apart,
}

/// A document on its way through stages that make several of one, a part at
/// a time.
enum Parts {
    /// What the stages before made of it.
    Docs(VecDeque<Document>),
    /// Some of its array's elements at a time, for an `$unwind`.
    Slices(Slices),
    /// What a `$lookup` joins to it, which the `$unwind` behind takes apart:
    /// mongod runs the two as one stage, which holds one joined document.
    Joined {
        outer: Document,
        as_field: String,
        nested: Box<Nested>,
        /// How many it gave.
        at: usize,
    },
    /// What a `$graphLookup` found for it, as [`Parts::Joined`].
    Found {
        outer: Document,
        as_field: String,
        found: Box<crate::graph_lookup::Found>,
    },
}

/// What a blocking stage made of its input.
enum Made {
    /// The order was an index's: the documents pass as they come.
    Passed,
    Sorted(Box<(Sort, Sorted)>),
    Groups(Box<Groups>),
    Buckets(Box<((Sorted, usize), Buckets)>),
    /// A `$setWindowFields`, over what its sort gave.
    Window(Box<Windowed>, Input),
    Count(Option<i64>),
    Whole(VecDeque<Document>),
}

/// Where a window takes its documents.
enum Input {
    Sorted(Box<(WindowSort, Sorted)>),
    /// From the stage ahead, as they come.
    Ahead(VecDeque<Document>),
}

/// The sort of a blocking stage: what an [`Intake`] borrows.
enum Order<'a> {
    Sort(Sort),
    Window(WindowSort),
    Buckets(BucketAuto<'a>),
    None,
}

impl Order<'_> {
    fn compare(&self, a: &[Bson], b: &[Bson]) -> std::cmp::Ordering {
        match self {
            Order::Sort(sort) => sort.compare(a, b),
            Order::Window(sort) => sort.compare(a, b),
            _ => std::cmp::Ordering::Equal,
        }
    }
}

/// A blocking stage taking its input.
enum Intake<'a> {
    Passes,
    Sort(&'a Sort, Sorting<'a>),
    Window(&'a WindowSort, Sorter<'a>),
    Buckets(Bucketing<'a>),
    Group(Box<Grouping<'a>>),
    Count(i64),
    Write(Writer<'a>),
    Whole(Vec<Document>, Option<Vec<Stored>>),
}

/// A pipeline that pulls.
pub(crate) struct Pipe {
    env: Env,
    stages: Vec<Bson>,
    ops: Vec<Op>,
    /// Encoded, and not yet in a batch.
    ready: VecDeque<Vec<u8>>,
    /// What the next batch has already.
    pub(crate) begun: Vec<Vec<u8>>,
    /// What its `$lookup`s' queries found in the plan cache is counted.
    pub(crate) joins: crate::agg_stream::JoinNotes,
    pub(crate) ran: Ran,
    ended: bool,
}

/// What its stages came to so far.
#[derive(Default)]
pub(crate) struct Ran {
    /// The places of the `$lookup`s run already, for documents before: what
    /// one reads once has been read.
    pub joins: std::cell::RefCell<BTreeSet<usize>>,
    /// A stage needed no more of what is ahead of it, which it closed.
    pub closed: std::cell::Cell<bool>,
}

fn name_of(stage: &Bson) -> &str {
    stage
        .as_document()
        .and_then(|d| d.keys().next())
        .map_or("", String::as_str)
}

fn spec_of(stage: &Bson) -> &Bson {
    stage
        .as_document()
        .and_then(|d| d.values().next())
        .unwrap_or(&Bson::Null)
}

/// Whether a stage's answer for a document needs no other document.
fn takes_each(stage: &Bson) -> bool {
    engine::is_per_document(stage)
        || matches!(
            name_of(stage),
            "$lookup"
                | "$graphLookup"
                | "$_secantusSortKey"
                | "$_secantusScore"
                | "$_secantusSetMetadata"
        )
        || name_of(stage) == engine::INHIBIT_OPTIMIZATION
}

/// Whether a stage can make several documents of one.
pub(crate) fn multiplies(stage: &Bson) -> bool {
    matches!(name_of(stage), "$unwind" | "$lookup" | "$graphLookup")
}

/// Where the `$unwind` is that takes apart what the `$lookup` or
/// `$graphLookup` at `at` joins.
pub(crate) fn unwound_join(stages: &[Bson], at: usize) -> Option<usize> {
    let as_field = spec_of(stages.get(at)?).as_document()?.get_str("as").ok();
    if !matches!(name_of(&stages[at]), "$lookup" | "$graphLookup") {
        return None;
    }
    let next = stages[at + 1..]
        .iter()
        .position(|s| name_of(s) != secantus_core::sbe::ENGINE_STAGE)?
        + at
        + 1;
    let path = match spec_of(&stages[next]) {
        _ if name_of(&stages[next]) != "$unwind" => None,
        Bson::Document(unwind) => unwind.get_str("path").ok(),
        Bson::String(path) => Some(&**path),
        _ => None,
    };
    let unwound = path.and_then(|p| p.strip_prefix('$'));
    (unwound.is_some() && unwound == as_field).then_some(next)
}

/// The pipeline with the stages mongod makes of others written out:
/// `$sortByCount` is a `$group` and a `$sort`, `$sample` a `$sort` by a
/// random key that keeps its first, `$bucket` a `$group` and a `$sort`, `$fill`
/// a `$setWindowFields` and an `$addFields`.
fn desugared(stages: &[Bson], vars: &Vars) -> Vec<Bson> {
    let mut out = Vec::with_capacity(stages.len());
    for stage in stages {
        match (name_of(stage), spec_of(stage)) {
            ("$sortByCount", by) if !matches!(by, Bson::String(s) if !s.starts_with('$')) => {
                out.push(Bson::Document(
                    bson::doc! {"$group": {"_id": by.clone(), "count": {"$sum": 1}}},
                ));
                out.push(Bson::Document(bson::doc! {"$sort": {"count": -1}}));
            }
            // One it refuses is the stage's own to report.
            ("$bucket", spec) => match secantus_core::pulled::bucket_stages(spec, vars) {
                Ok(stages) => out.extend(stages),
                Err(_) => out.push(stage.clone()),
            },
            ("$fill", Bson::Document(spec)) => {
                use secantus_core::fill;
                let (window, values) = (fill::window(spec), fill::values(spec));
                if window.is_none() && values.is_none() {
                    out.push(stage.clone());
                }
                out.extend(window.map(|w| Bson::Document(bson::doc! {"$setWindowFields": w})));
                out.extend(values.map(|v| Bson::Document(bson::doc! {"$addFields": v})));
            }
            ("$sample", Bson::Document(spec)) if spec.len() == 1 => {
                let size = spec.get("size").and_then(crate::aggregate::sample_size);
                let Some(size) = size.filter(|n| *n > 0) else {
                    out.push(stage.clone());
                    continue;
                };
                out.push(Bson::Document(
                    bson::doc! {"$sort": {"$rand": {"$meta": "randVal"}}},
                ));
                out.push(Bson::Document(bson::doc! {"$limit": size}));
            }
            _ => out.push(stage.clone()),
        }
    }
    out
}

/// The blocking stages that hold what their budget lets them, and not their
/// whole input.
const INTAKE: &[&str] = &[
    "$sort",
    "$group",
    "$bucketAuto",
    "$setWindowFields",
    "$_internalSetWindowFields",
    "$count",
    "$out",
    "$merge",
];

impl Pipe {
    /// The pipeline of `stages`, their engine markers among them
    /// ([`secantus_core::sbe::mark`]). `leading`: what the query layer does
    /// for a leading `$sort` or window ([`engine::leading_sort`]).
    /// `project`: the projection that layer runs below a leading sort.
    pub(crate) fn new(
        env: Env,
        stages: &[Bson],
        leading: Option<(bool, bool)>,
        mut project: Option<Projected>,
    ) -> Pipe {
        let stages = desugared(stages, &env.vars);
        let mut ops: Vec<Op> = Vec::new();
        let mut sbe = false;
        let mut at = 0;
        while at < stages.len() {
            let stage = &stages[at];
            let name = name_of(stage);
            if name == secantus_core::sbe::ENGINE_STAGE {
                sbe = matches!(spec_of(stage), Bson::Boolean(true));
                at += 1;
                continue;
            }
            let run =
                |from: usize| from + stages[from..].iter().take_while(|s| takes_each(s)).count();
            let mut end = at + 1;
            let keep = |end: usize| {
                stages[end..]
                    .iter()
                    .find(|s| !matches!(name_of(s), "$skip" | "$limit"))
                    .is_some_and(|s| name_of(s) == "$sort")
            };
            let paging = |name: &str| {
                spec_of(stage)
                    .as_document()
                    .is_none()
                    .then(|| engine::paging_count(stage, name))
                    .flatten()
            };
            let kind = match name {
                _ if takes_each(stage) => {
                    end = run(at);
                    Kind::Each {
                        take: stages[at..end].iter().any(multiplies).then_some(1),
                        held: VecDeque::new(),
                        parts: Vec::new(),
                        keep: keep(end),
                    }
                }
                "$unionWith" => Kind::Union {
                    opened: None,
                    examined: (0, 0),
                    end: End::Open,
                },
                "$facet" => Kind::Facet { done: false },
                "$skip" if paging("$skip").is_some() => Kind::Page {
                    skip: paging("$skip").unwrap_or(0),
                    limit: None,
                },
                "$limit" if paging("$limit").is_some_and(|n| n > 0) => Kind::Page {
                    skip: 0,
                    limit: paging("$limit"),
                },
                _ => {
                    if !INTAKE.contains(&name) {
                        end = run(at + 1);
                    }
                    Kind::Blocking {
                        leading,
                        project: (name == "$sort").then(|| project.take()).flatten(),
                        keep: name == "$group" && !sbe && keep(end),
                        made: None,
                    }
                }
            };
            ops.push(Op {
                at: at..end,
                sbe,
                reads: secantus_core::pipeline_prefix_fields(&stages[at..]),
                kind,
            });
            at = end;
        }
        Pipe {
            env,
            stages,
            ops,
            ready: VecDeque::new(),
            begun: Vec::new(),
            joins: Default::default(),
            ran: Default::default(),
            ended: false,
        }
    }

    /// What the unions ahead of the first stage that waits examined is
    /// counted, but for what closing them adds: `counted`.
    fn unions_counted(&mut self, counted: Ahead) {
        let waits = |op: &Op| matches!(op.kind, Kind::Blocking { .. } | Kind::Facet { .. });
        let at = self.ops.iter().position(waits).unwrap_or(self.ops.len());
        let last = counted.last.unwrap_or_default();
        let mut open = (counted.open.0 - last.0, counted.open.1 - last.1);
        for (behind, op) in self.ops[..at].iter_mut().rev().enumerate() {
            if let Kind::Union { examined, end, .. } = &mut op.kind {
                if behind == 0 && counted.last.is_some() {
                    (*examined, *end) = (last, End::Counted);
                } else {
                    (*examined, *end) = (std::mem::take(&mut open), End::Apart);
                }
            }
        }
    }

    /// Whether a `$sort` of it ran.
    pub(crate) fn sorted(&self) -> bool {
        self.ops.iter().any(|op| {
            matches!(
                &op.kind,
                Kind::Blocking {
                    made: Some(Made::Sorted(_)),
                    ..
                }
            )
        })
    }

    /// The next documents, for a pipeline inside a stage of another, which
    /// runs as that one does.
    fn next_nested(&mut self, storage: &dyn Storage, source: Source) -> R<Option<Chunk>> {
        let _engine = secantus_core::sbe::enter(false);
        Cx {
            env: &self.env,
            stages: &self.stages,
            ran: &self.ran,
            storage,
            source: Some(source),
            given: None,
            more: false,
        }
        .pull(&mut self.ops)
    }

    /// Up to `want` documents (0: as many as fit) within `max_bytes`, and
    /// whether the pipeline was asked past its last.
    pub(crate) fn next_batch(
        &mut self,
        storage: &dyn Storage,
        source: Source,
        want: usize,
        max_bytes: usize,
    ) -> R<(Vec<Vec<u8>>, bool)> {
        let _active = secantus_core::collation::activate(self.env.collation.as_ref());
        let _command = crate::aggregate::InCommand::enter(&self.env.ns);
        let _engine = secantus_core::sbe::enter(false);
        let _disk_use = secantus_core::memlimit::allow_disk_use(
            self.env.command.get_bool("allowDiskUse").unwrap_or(true),
        );
        let _budgets = secantus_core::memlimit::with_budgets(self.env.budgets);
        let _spill = secantus_core::spill_table::with_tables(storage.spill_tables());
        let _constant_vars = secantus_core::expr_rewrite::constant_vars(&self.env.vars);
        let _pools = self
            .stages
            .iter()
            .any(|s| name_of(s) == "$lookup")
            .then(crate::aggregate::keep_pools);
        let _joins = crate::agg_stream::note_joins(&mut self.joins);
        // The run's calls and works are not modelled, only its answers, its
        // spills and what its joins find in the plan cache.
        secantus_core::deadline::yields_unmodelled();
        let mut out = std::mem::take(&mut self.begun);
        let mut bytes: usize = out.iter().map(Vec::len).sum();
        loop {
            while let Some(blob) = self.ready.pop_front() {
                if !out.is_empty() && bytes + blob.len() > max_bytes {
                    self.ready.push_front(blob);
                    return Ok((out, false));
                }
                bytes += blob.len();
                out.push(blob);
                if want > 0 && out.len() >= want {
                    return Ok((out, false));
                }
            }
            if self.ended {
                return Ok((out, true));
            }
            let mut cx = Cx {
                env: &self.env,
                stages: &self.stages,
                ran: &self.ran,
                storage,
                source: Some(source),
                given: None,
                more: false,
            };
            match cx.pull(&mut self.ops)? {
                None => self.ended = true,
                Some(Chunk::Raw(blobs)) => {
                    for b in &blobs {
                        fits(b.len(), &self.env.ns)?;
                    }
                    self.ready.extend(blobs);
                }
                Some(Chunk::Docs(docs, _)) => {
                    for d in docs {
                        self.ready.push_back(cx.encoded(&d)?);
                    }
                }
            }
        }
    }
}

struct Cx<'a, 's> {
    env: &'a Env,
    stages: &'a [Bson],
    ran: &'a Ran,
    storage: &'a dyn Storage,
    /// `None`: there is no more than `given`.
    source: Option<Source<'s>>,
    /// What comes before the source's.
    given: Option<Chunk>,
    /// The source's end is not the pipeline's: it is a facet's, given its
    /// input a chunk at a time.
    more: bool,
}

impl<'e> Cx<'e, '_> {
    /// The next documents the last of `ops` makes; `None` once it has made
    /// its last.
    fn pull(&mut self, ops: &mut [Op]) -> R<Option<Chunk>> {
        secantus_core::deadline::check_now()?;
        let Some((op, ahead)) = ops.split_last_mut() else {
            if let Some(chunk) = self.given.take() {
                return Ok(Some(chunk));
            }
            return Ok(match &mut self.source {
                Some(source) => source(self.storage)?.map(Chunk::Raw),
                None => None,
            });
        };
        let _engine = secantus_core::sbe::enter(op.sbe);
        let at = op.at.clone();
        match &mut op.kind {
            Kind::Each {
                take,
                held,
                parts,
                keep,
            } => loop {
                if !parts.is_empty() {
                    match self.through_parts(parts, at.end)? {
                        Some(docs) => return Ok(Some(Chunk::Docs(docs, None))),
                        None => continue,
                    }
                }
                let (docs, stores) = if held.is_empty() {
                    let Some(chunk) = self.pull(ahead)? else {
                        return Ok(None);
                    };
                    self.decoded(chunk, op.reads.as_ref())?
                } else {
                    (std::mem::take(held).into(), None)
                };
                let Some(n) = take else {
                    let (docs, stores) = self.run(docs, stores, at.clone(), *keep)?;
                    if !docs.is_empty() {
                        return Ok(Some(Chunk::Docs(docs, stores)));
                    }
                    continue;
                };
                let (docs, stores) = if docs.len() > *n {
                    let mut docs = VecDeque::from(docs);
                    *held = docs.split_off(*n);
                    (docs.into(), None)
                } else {
                    (docs, stores)
                };
                let ran = docs.len();
                let again = docs.clone();
                crate::aggregate::take_joined();
                let made = self.within(4 * MADE_AT_ONCE, || {
                    self.run(docs, stores, at.clone(), *keep)
                })?;
                let Some((docs, stores)) = made else {
                    if ran == 1 {
                        parts.push((Parts::Docs(again.into()), at.start));
                    } else {
                        let rest = std::mem::take(held);
                        *held = again.into_iter().chain(rest).collect();
                        *n = (ran / 8).max(1);
                    }
                    continue;
                };
                let made: usize = docs.iter().map(secantus_core::memlimit::bson_len).sum();
                let each = made.max(crate::aggregate::take_joined()) / ran.max(1);
                *n = (MADE_AT_ONCE / each.max(1)).clamp(1, ran.max(1) * 2);
                if !docs.is_empty() {
                    return Ok(Some(Chunk::Docs(docs, stores)));
                }
            },
            Kind::Page { skip, limit } => loop {
                if *limit == Some(0) {
                    return Ok(None);
                }
                let Some(chunk) = self.pull(ahead)? else {
                    return Ok(None);
                };
                let sorted = ahead
                    .last()
                    .is_some_and(|op| name_of(&self.stages[op.at.start]) == "$sort");
                let page = |len: usize, skip: &mut usize, limit: &mut Option<usize>| {
                    let from = (*skip).min(len);
                    *skip -= from;
                    let to = limit.map_or(len, |l| len.min(from.saturating_add(l)));
                    if let Some(l) = limit {
                        *l -= to - from;
                    }
                    from..to
                };
                let chunk = match chunk {
                    Chunk::Raw(mut blobs) => {
                        let part = page(blobs.len(), skip, limit);
                        blobs.truncate(part.end);
                        blobs.drain(..part.start);
                        (!blobs.is_empty()).then_some(Chunk::Raw(blobs))
                    }
                    Chunk::Docs(mut docs, mut stores) => {
                        let part = page(docs.len(), skip, limit);
                        docs.truncate(part.end);
                        docs.drain(..part.start);
                        if let Some(st) = stores.as_mut() {
                            st.truncate(part.end);
                            st.drain(..part.start);
                        }
                        (!docs.is_empty()).then_some(Chunk::Docs(docs, stores))
                    }
                };
                // A `$sort` takes the `$limit` behind it in.
                if *limit == Some(0) && !sorted {
                    self.close(ahead);
                }
                if chunk.is_some() {
                    return Ok(chunk);
                }
            },
            Kind::Blocking {
                leading,
                project,
                keep,
                made,
            } => {
                let made = match made {
                    Some(made) => made,
                    None => {
                        let stage = &self.stages[at.start];
                        // The stage's own checks of its argument.
                        if name_of(stage) == "$count" {
                            self.run(Vec::new(), None, at.clone(), false)?;
                        }
                        let order = self.order(at.start, *leading, op.sbe)?;
                        let cmp = |a: &[Bson], b: &[Bson]| order.compare(a, b);
                        let mut intake = self.intake(stage, &order, &cmp)?;
                        if !matches!(intake, Intake::Passes) {
                            while let Some(chunk) = self.pull(ahead)? {
                                let reads = op.reads.as_ref();
                                let project = project.as_ref();
                                self.take(&mut intake, chunk, stage, reads, project, *leading)?;
                            }
                        }
                        let done = self.taken(intake, at.clone(), *leading)?;
                        made.insert(self.made(done, order, at.start))
                    }
                };
                let given = self.give(made, at.start, *keep, op.reads.as_ref(), ahead)?;
                if given.is_none() && crate::union_reads::closes(name_of(&self.stages[at.start])) {
                    self.close(ahead);
                }
                Ok(given)
            }
            Kind::Union {
                opened,
                examined,
                end,
            } => {
                if opened.is_none() {
                    if let Some(chunk) = self.pull(ahead)? {
                        return Ok(Some(chunk));
                    }
                    if self.more {
                        return Ok(None);
                    }
                }
                let env = self.env;
                let spec = spec_of(&self.stages[at.start]);
                let (next, read) = crate::foreign_reads::apart(|| {
                    let union = match opened {
                        Some(union) => union,
                        None => opened.insert(crate::aggregate::open_union(
                            Some(spec),
                            &env.db,
                            &env.vars,
                            self.storage,
                            env.collation.as_ref(),
                        )?),
                    };
                    union.next(self.storage)
                });
                let next = next?;
                if *end == End::Open {
                    examined.0 += read.0;
                    examined.1 += read.1;
                    if next.is_none() {
                        *end = End::Counted;
                        crate::foreign_reads::note(examined.0, examined.1);
                    }
                }
                Ok(next.map(|docs| Chunk::Docs(docs, None)))
            }
            Kind::Facet { done } => {
                if std::mem::replace(done, true) {
                    return Ok(None);
                }
                self.facets(at.start, ahead)
                    .map(|doc| Some(Chunk::Raw(vec![doc])))
            }
        }
    }

    /// A stage needs no more of what the stages `ahead` of it make.
    fn close(&self, ahead: &mut [Op]) {
        for op in ahead {
            if let Kind::Union { examined, .. } = &mut op.kind {
                let (keys, docs) = std::mem::take(examined);
                crate::foreign_reads::note(keys, docs);
            }
        }
        self.ran.closed.set(true);
    }

    /// The sort of the blocking stage at `at`.
    fn order(&self, at: usize, leading: Option<(bool, bool)>, sbe: bool) -> R<Order<'e>> {
        let stage = &self.stages[at];
        let order = match name_of(stage) {
            "$sort" => Sort::of_stage(self.stages, at, leading, sbe)
                .map_err(|f| self.fault(of_plan(f, leading)))?
                .map(|mut sort| {
                    if let Some(reads) = &self.env.facet {
                        sort.in_facet(reads.clone());
                    }
                    Order::Sort(sort)
                }),
            "$setWindowFields" => WindowSort::of_stage(self.stages, at, leading)
                .map_err(|f| self.fault(f))?
                .map(|mut sort| {
                    if let Some(reads) = &self.env.facet {
                        sort.in_facet(reads.clone());
                    }
                    Order::Window(sort)
                }),
            "$bucketAuto" => Some(Order::Buckets(
                BucketAuto::parse(spec_of(stage)).map_err(|f| self.fault(f))?,
            )),
            _ => None,
        };
        Ok(order.unwrap_or(Order::None))
    }

    /// The blocking `stage`, about to take its input in `order`. `cmp`:
    /// [`Order::compare`].
    fn intake<'a>(
        &self,
        stage: &'a Bson,
        order: &'a Order<'a>,
        cmp: &'a dyn Fn(&[Bson], &[Bson]) -> std::cmp::Ordering,
    ) -> R<Intake<'a>>
    where
        'e: 'a,
    {
        Ok(match (name_of(stage), order) {
            (_, Order::Sort(sort)) => Intake::Sort(sort, Sorting::new(sort, cmp)),
            (_, Order::Window(sort)) => Intake::Window(sort, sort.sorter(cmp)),
            (_, Order::Buckets(buckets)) => Intake::Buckets(Bucketing::new(buckets)),
            ("$sort" | "$setWindowFields" | "$_internalSetWindowFields", _) => Intake::Passes,
            ("$group", _) => {
                let grouping =
                    Grouping::large(spec_of(stage), &self.env.vars).map_err(|f| self.fault(f))?;
                Intake::Group(Box::new(grouping))
            }
            ("$out" | "$merge", _) => {
                let env = self.env;
                let place = crate::agg_write::Place {
                    db: &env.db,
                    coll: Some(&env.coll),
                    vars: &env.vars,
                    storage: self.storage,
                    collation: env.collation.as_ref(),
                    bypass: env
                        .command
                        .get_bool("bypassDocumentValidation")
                        .unwrap_or(false),
                };
                match Writer::of(stage, place)? {
                    Some(writer) => Intake::Write(writer),
                    None => Intake::Whole(Vec::new(), None),
                }
            }
            ("$count", _) if spec_of(stage).as_str().is_some() => Intake::Count(0),
            _ => Intake::Whole(Vec::new(), Some(Vec::new())),
        })
    }

    /// Give `chunk` to `intake`, `stage`'s, which reads the fields in `reads`
    /// of each document.
    fn take(
        &self,
        intake: &mut Intake,
        chunk: Chunk,
        stage: &Bson,
        reads: Option<&BTreeSet<String>>,
        project: Option<&Projected>,
        leading: Option<(bool, bool)>,
    ) -> R<()> {
        // Of the query's plan, or a stage of the pipeline's own.
        let refused = |f| self.fault(of_plan(f, leading));
        match intake {
            Intake::Passes => {}
            Intake::Sort(sort, sorting) => match (chunk, project.map(|p| &**p)) {
                (Chunk::Raw(blobs), Some((spec, query))) if sort.takes_raw() => {
                    let whole = projects_once(spec);
                    for blob in blobs {
                        let doc = crate::util::decode_doc(&blob)?;
                        secantus_core::projection::apply_projection(&doc, spec, query.as_ref())
                            .and_then(|held| sorting.add_projected(&doc, blob, &held, whole))
                            .map_err(refused)?;
                    }
                }
                (Chunk::Raw(blobs), _) if sort.takes_raw() => blobs
                    .into_iter()
                    .try_for_each(|b| sorting.add_raw(b))
                    .map_err(refused)?,
                (chunk, _) => {
                    let (docs, stores) = self.decoded(chunk, reads)?;
                    sorting.add(docs, stores).map_err(refused)?;
                }
            },
            Intake::Window(sort, sorter) => {
                let (docs, stores) = self.decoded(chunk, reads)?;
                sort.add(sorter, docs, stores, &self.env.vars)
                    .map_err(|f| self.fault(f))?;
            }
            Intake::Buckets(buckets) => {
                for doc in self.decoded(chunk, reads)?.0 {
                    buckets
                        .add(doc, &self.env.vars)
                        .map_err(|f| self.fault(f))?;
                }
            }
            Intake::Group(grouping) => {
                let (docs, stores) = self.decoded(chunk, reads)?;
                let mut stores = stores.map(Vec::into_iter);
                for doc in docs {
                    let mut store = stores.as_mut().and_then(Iterator::next);
                    grouping.add(&doc, store.as_mut()).map_err(|f| {
                        self.named(f, || vec![doc.clone()], std::slice::from_ref(stage))
                    })?;
                }
            }
            Intake::Count(n) => {
                *n += match chunk {
                    Chunk::Raw(blobs) => blobs.len(),
                    Chunk::Docs(docs, _) => docs.len(),
                } as i64;
            }
            Intake::Write(writer) => writer.add(self.decoded(chunk, reads)?.0)?,
            Intake::Whole(all, stores) => {
                let (docs, kept) = self.decoded(chunk, reads)?;
                all.extend(docs);
                *stores = stores.take().zip(kept).map(|(mut all, st)| {
                    all.extend(st);
                    all
                });
            }
        }
        Ok(())
    }

    /// `intake`, the stage's at `at`, once its input has ended.
    fn taken(&self, intake: Intake, at: Range<usize>, leading: Option<(bool, bool)>) -> R<Taken> {
        let fault = |f| self.fault(f);
        Ok(match intake {
            Intake::Passes => Taken::Nothing,
            Intake::Sort(_, sorting) => Taken::Sorted(
                sorting
                    .finish()
                    .map_err(|f| self.fault(of_plan(f, leading)))?,
            ),
            Intake::Window(_, sorter) => Taken::Sorted(sorter.finish().map_err(fault)?),
            Intake::Buckets(buckets) => Taken::Counted(buckets.finish().map_err(fault)?),
            Intake::Group(grouping) => {
                Taken::Made(Made::Groups(Box::new(grouping.finish().map_err(fault)?)))
            }
            Intake::Count(n) => Taken::Made(Made::Count(Some(n))),
            Intake::Write(writer) => {
                writer.finish()?;
                Taken::Made(Made::Whole(VecDeque::new()))
            }
            Intake::Whole(docs, stores) => {
                let first = self.stages[..at.start]
                    .iter()
                    .all(|s| matches!(name_of(s), "$match" | secantus_core::sbe::ENGINE_STAGE));
                let _leading = leading
                    .filter(|_| first)
                    .map(|(blocking, sbe)| engine::leading_sort(blocking, sbe));
                let (docs, _) = self.run(docs, stores, at, false)?;
                Taken::Made(Made::Whole(docs.into()))
            }
        })
    }

    /// What the stage at `at` hands on from, its sort's order with it.
    fn made(&self, taken: Taken, order: Order, at: usize) -> Made {
        let window = || {
            let after = secantus_core::pulled::fields_read(&self.stages[at + 1..]);
            let presorted = name_of(&self.stages[at]) == "$_internalSetWindowFields";
            Box::new(Windowed::new(spec_of(&self.stages[at]), presorted, after))
        };
        match (taken, order) {
            (Taken::Made(made), _) => made,
            (Taken::Counted(sorted), _) => Made::Buckets(Box::new((sorted, Buckets::default()))),
            (Taken::Sorted(sorted), Order::Sort(sort)) => Made::Sorted(Box::new((sort, sorted))),
            (Taken::Sorted(sorted), Order::Window(sort)) => {
                Made::Window(window(), Input::Sorted(Box::new((sort, sorted))))
            }
            _ if name_of(&self.stages[at]) == "$sort" => Made::Passed,
            _ => Made::Window(window(), Input::Ahead(VecDeque::new())),
        }
    }

    /// The next documents of what the blocking stage at `at` made.
    fn give(
        &mut self,
        made: &mut Made,
        at: usize,
        keep: bool,
        reads: Option<&BTreeSet<String>>,
        ahead: &mut [Op],
    ) -> R<Option<Chunk>> {
        let stage = &self.stages[at];
        let (mut docs, mut bytes) = (Vec::new(), 0);
        let size = secantus_core::memlimit::bson_len;
        match made {
            Made::Passed => return self.pull(ahead),
            Made::Sorted(sorted) => {
                let (sort, sorted) = sorted.as_mut();
                let mut blobs = Vec::new();
                while bytes < CHUNK {
                    match sort.next(sorted).map_err(|f| self.fault(f))? {
                        None => break,
                        Some(Row::Raw(blob) | Row::Read(blob, _)) => {
                            bytes += blob.len();
                            blobs.push(blob);
                        }
                        Some(Row::Doc(doc)) => {
                            bytes += size(&doc);
                            docs.push(doc);
                        }
                    }
                }
                if !blobs.is_empty() {
                    return Ok(Some(Chunk::Raw(blobs)));
                }
            }
            Made::Groups(groups) => {
                while bytes < CHUNK {
                    let Some(doc) = groups.next_group().map_err(|f| self.fault(f))? else {
                        break;
                    };
                    bytes += size(&doc);
                    docs.push(doc);
                }
                let stores =
                    keep.then(|| secantus_core::pulled::group_stores(spec_of(stage), &docs));
                return Ok((!docs.is_empty()).then_some(Chunk::Docs(docs, stores)));
            }
            Made::Buckets(made) => {
                let buckets = BucketAuto::parse(spec_of(stage)).map_err(|f| self.fault(f))?;
                let (sorted, so_far) = made.as_mut();
                while bytes < CHUNK {
                    let Some(doc) = buckets
                        .next_bucket(sorted, so_far, &self.env.vars)
                        .map_err(|f| self.fault(f))?
                    else {
                        break;
                    };
                    bytes += size(&doc);
                    docs.push(doc);
                }
            }
            Made::Window(window, input) => {
                let env = self.env;
                // What went wrong ahead of the stage is not its own to name.
                let mut failed = None;
                let next = window.next(
                    &mut || match input {
                        Input::Sorted(sorted) => sorted.0.next(&mut sorted.1, &env.vars),
                        Input::Ahead(held) => loop {
                            if let Some(doc) = held.pop_front() {
                                return Ok(Some((doc, None)));
                            }
                            let pulled = match self.pull(ahead) {
                                Ok(None) => return Ok(None),
                                Ok(Some(chunk)) => self.decoded(chunk, reads),
                                Err(e) => Err(e),
                            };
                            match pulled {
                                Ok((docs, _)) => *held = docs.into(),
                                Err(e) => {
                                    failed = Some(e);
                                    return Err(Fallback::Defer);
                                }
                            }
                        },
                    },
                    &env.vars,
                    CHUNK,
                );
                docs = match (next, failed) {
                    (_, Some(e)) => return Err(e),
                    (next, None) => next.map_err(|f| self.fault(f))?,
                };
            }
            Made::Count(n) => {
                if let Some(n) = n.take().filter(|n| *n > 0) {
                    let n = i32::try_from(n).map_or(Bson::Int64(n), Bson::Int32);
                    let mut doc = Document::new();
                    doc.insert(spec_of(stage).as_str().unwrap_or_default(), n);
                    docs.push(doc);
                }
            }
            Made::Whole(made) => {
                while bytes < CHUNK {
                    let Some(doc) = made.pop_front() else { break };
                    bytes += size(&doc);
                    docs.push(doc);
                }
            }
        }
        Ok((!docs.is_empty()).then_some(Chunk::Docs(docs, None)))
    }

    /// The documents of `chunk`, with only the fields in `reads` of each.
    fn decoded(
        &self,
        chunk: Chunk,
        reads: Option<&BTreeSet<String>>,
    ) -> R<(Vec<Document>, Option<Vec<Stored>>)> {
        Ok(match chunk {
            Chunk::Raw(blobs) => {
                let docs = match reads {
                    Some(fields) => crate::util::decode_docs_minimal(blobs, fields)?,
                    None => crate::util::decode_docs(blobs)?,
                };
                (docs, None)
            }
            Chunk::Docs(docs, stores) => (docs, stores),
        })
    }

    /// Run the stages at `at` over `docs`. `keep`: with the storage they
    /// leave each document in.
    fn run(
        &self,
        docs: Vec<Document>,
        stores: Option<Vec<Stored>>,
        at: Range<usize>,
        keep: bool,
    ) -> R<(Vec<Document>, Option<Vec<Stored>>)> {
        let env = self.env;
        let _behind = engine::behind_stages(&self.stages[..at.start]);
        let _again = self.joining(at.clone());
        let _keep = keep.then(engine::keep_left_stores);
        engine::set_left_stores(None);
        engine::carry_stores(stores);
        let docs = crate::aggregate::run_segmented_ahead(
            docs,
            &self.stages[at.clone()],
            &self.stages[at.end..],
            &env.db,
            Some(&env.coll),
            &env.vars,
            self.storage,
            env.collation.as_ref(),
            &env.command,
            None,
        )?;
        let stores = engine::take_left_stores().filter(|st| keep && st.len() == docs.len());
        Ok((docs, stores))
    }

    /// The stages at `at` are about to run, its `$lookup`s for the first time
    /// or for more documents.
    fn joining(&self, at: Range<usize>) -> crate::foreign_reads::Flag {
        let mut joins = at
            .filter(|i| name_of(&self.stages[*i]) == "$lookup")
            .peekable();
        let any = joins.peek().is_some();
        let mut ran = self.ran.joins.borrow_mut();
        // Each is noted.
        let new = joins.filter(|i| ran.insert(*i)).count();
        crate::foreign_reads::continued(any && new == 0)
    }

    /// What `run` makes; `None` when that is more than `most` bytes, and its
    /// stages are to run again over the same documents.
    fn within<T>(&self, most: usize, run: impl FnOnce() -> R<T>) -> R<Option<T>> {
        let joins = crate::agg_stream::joins_run();
        let (ran, read) = (
            self.ran.joins.borrow().clone(),
            crate::foreign_reads::so_far(),
        );
        let limit = secantus_core::memlimit::limit_made(most);
        let made = run();
        if made.is_ok() || !limit.hit() {
            return made.map(Some);
        }
        crate::agg_stream::joins_run_again(&joins);
        self.ran.joins.replace(ran);
        crate::foreign_reads::back_to(read);
        Ok(None)
    }

    /// Take the next of `parts` through the stages up to `end`: what they
    /// make of it, or `None` when it made nothing or was taken further apart.
    fn through_parts(
        &self,
        parts: &mut Vec<(Parts, usize)>,
        end: usize,
    ) -> R<Option<Vec<Document>>> {
        let Some((part, from)) = parts.last_mut() else {
            return Ok(None);
        };
        let from = *from;
        // The document, and the place of its array's first element.
        let (doc, first) = match part {
            Parts::Docs(docs) => (docs.pop_front(), 0),
            Parts::Slices(slices) => {
                let first = slices.given();
                (slices.next_slice(), first)
            }
            Parts::Joined {
                outer,
                as_field,
                nested,
                at,
            } => {
                let first = *at;
                let docs = {
                    let _sub = crate::aggregate::in_lookup();
                    nested.next(self.storage)?
                };
                let doc = match docs {
                    None if first > 0 => None,
                    // One that joins nothing has an empty array.
                    docs => {
                        let docs = docs.unwrap_or_default();
                        *at += docs.len().max(1);
                        let mut doc = outer.clone();
                        let docs = docs.into_iter().map(Bson::Document).collect();
                        crate::aggregate::set_field_path(&mut doc, as_field, Bson::Array(docs));
                        Some(doc)
                    }
                };
                (doc, first)
            }
            Parts::Found {
                outer,
                as_field,
                found,
            } => {
                let first = found.given();
                let docs = found.next()?;
                let doc = (first == 0 || !docs.is_empty()).then(|| {
                    let mut doc = outer.clone();
                    let docs = docs.into_iter().map(Bson::Document).collect();
                    crate::aggregate::set_field_path(&mut doc, as_field, Bson::Array(docs));
                    doc
                });
                // One that found nothing has an empty array, once.
                if first == 0 && found.given() == 0 {
                    let doc = doc.map(|doc| VecDeque::from([doc])).unwrap_or_default();
                    *part = Parts::Docs(doc);
                    return Ok(None);
                }
                (doc, first)
            }
        };
        let Some(doc) = doc else {
            parts.pop();
            return Ok(None);
        };
        // Where it can be taken apart: an `$unwind`, or a `$lookup` or
        // `$graphLookup` that one unwinds.
        let split = (from..end).find(|at| {
            name_of(&self.stages[*at]) == "$unwind" || unwound_join(self.stages, *at).is_some()
        });
        let run = |docs, at| {
            engine::unwind_from(first);
            let ran = self.run(docs, None, at, false);
            engine::unwind_from(0);
            ran.map(|(docs, _)| docs)
        };
        let some = |docs: Vec<Document>| (!docs.is_empty()).then_some(docs);
        let Some(split) = split else {
            return run(vec![doc], from..end).map(some);
        };
        let whole = self.within(4 * MADE_AT_ONCE, || run(vec![doc.clone()], from..end))?;
        if let Some(docs) = whole {
            return Ok(some(docs));
        }
        if split > from {
            let docs = run(vec![doc], from..split)?;
            parts.push((Parts::Docs(docs.into()), split));
        } else if name_of(&self.stages[split]) == "$unwind" {
            match Slices::of(doc, spec_of(&self.stages[split]), MADE_AT_ONCE, first) {
                Ok(slices) => parts.push((Parts::Slices(slices), split)),
                // What the stages behind make of it is too much.
                Err(doc) => {
                    let docs = run(vec![doc], split..split + 1)?;
                    parts.push((Parts::Docs(docs.into()), split + 1));
                }
            }
        } else {
            let unwind = unwound_join(self.stages, split).unwrap_or(split + 1);
            parts.push((self.joined_parts(split, doc)?, unwind));
        }
        Ok(None)
    }

    /// `outer` for the `$lookup` or `$graphLookup` at `at`, with what it joins
    /// read as the `$unwind` behind it takes it.
    fn joined_parts(&self, at: usize, outer: Document) -> R<Parts> {
        let env = self.env;
        let spec = spec_of(&self.stages[at]);
        if name_of(&self.stages[at]) == "$graphLookup" {
            let mut searches = crate::graph_lookup::Searches::of(
                Some(spec),
                &env.db,
                &env.vars,
                self.storage,
                env.collation.as_ref(),
            )?;
            return Ok(Parts::Found {
                found: Box::new(searches.search(&outer)?),
                as_field: searches.as_field().to_string(),
                outer,
            });
        }
        let as_field = spec.as_document().and_then(|d| d.get_str("as").ok());
        let _again = self.joining(at..at + 1);
        let (outer, nested) = crate::aggregate::open_lookup(
            spec,
            outer,
            &env.db,
            &env.vars,
            self.storage,
            env.collation.as_ref(),
        )?;
        Ok(Parts::Joined {
            outer,
            as_field: as_field.unwrap_or_default().to_string(),
            nested: Box::new(nested),
            at: 0,
        })
    }

    fn fault(&self, fault: Fallback) -> CommandError {
        self.named(fault, Vec::new, &[])
    }

    /// An engine's `fault` as mongod words it, from the documents and the
    /// stages it came of where the engine did not name it.
    fn named(
        &self,
        fault: Fallback,
        docs: impl FnOnce() -> Vec<Document>,
        stages: &[Bson],
    ) -> CommandError {
        crate::aggregate::stage_fault(
            &fault,
            docs,
            stages,
            &self.env.vars,
            self.env.collation.as_ref(),
            Some(&self.env.ns),
        )
    }

    /// `doc` as the reply holds it, unless it is too large for one.
    fn encoded(&self, doc: &Document) -> R<Vec<u8>> {
        let blob = crate::util::encode_kept(doc)?;
        fits(blob.len(), &self.env.ns)?;
        Ok(blob)
    }
}

/// Refuse a document of `len` bytes if none that long can be returned.
pub(crate) fn fits(len: usize, ns: &str) -> R<()> {
    if len > crate::find::BSON_OBJ_MAX_INTERNAL_SIZE {
        return Err(crate::find::oversize(
            &format!("Executor error during aggregate command on namespace: {ns}"),
            len,
        ));
    }
    Ok(())
}

/// One pipeline of a `$facet`, given its input a chunk at a time, as mongod's
/// `TeeBuffer` hands each of them the same documents.
struct Facet {
    name: String,
    pipe: Pipe,
    /// Where its first blocking stage is among its ops.
    blocks: usize,
    docs: Vec<Vec<u8>>,
}

impl Cx<'_, '_> {
    /// The document the `$facet` at `at` makes of what `ahead` gives.
    fn facets(&mut self, at: usize, ahead: &mut [Op]) -> R<Vec<u8>> {
        let pipelines = crate::aggregate::facet_pipelines(Some(spec_of(&self.stages[at])))?;
        // mongod reads the fields that they all read together, and each is
        // given those (measured 8.2.11, 2026-12-29).
        let reads = secantus_core::pulled::fields_read(&self.stages[at..=at]);
        let env = Env {
            facet: Some(reads.clone()),
            ..self.env.clone()
        };
        let mut facets = Vec::new();
        for (name, stages) in &pipelines {
            crate::stage_parse::facet_problem(stages, false)?;
            let mut pipe = Pipe::new(env.clone(), stages, None, None);
            let blocks = pipe
                .ops
                .iter()
                .position(|op| matches!(op.kind, Kind::Blocking { .. }))
                .unwrap_or(pipe.ops.len());
            // What it is given as it was read.
            for op in pipe.ops.iter_mut().take(blocks + 1) {
                op.reads = reads.clone();
            }
            facets.push(Facet {
                name: name.to_string(),
                pipe,
                blocks,
                docs: Vec::new(),
            });
        }
        // The size of the document being built (RM-211).
        let mut used = 0usize;
        let (first, input) = self.feed(&mut facets, &mut used, reads.as_ref(), ahead)?;
        self.facets_read(&pipelines, input, ahead);
        let among = facets.len();
        for i in (first..among).chain(0..first) {
            let facet = &mut facets[i];
            let before = secantus_core::memlimit::sorted_so_far();
            let Pipe {
                env,
                stages,
                ops,
                ran,
                ..
            } = &mut facet.pipe;
            let _nested = crate::foreign_reads::nested();
            let mut cx = Cx {
                env,
                stages,
                ran,
                storage: self.storage,
                source: None,
                given: None,
                more: false,
            };
            while let Some(chunk) = cx.pull(ops)? {
                for (doc, size) in cx.listed(chunk)? {
                    used += size;
                    secantus_core::memlimit::facet_fits(used).map_err(|f| cx.fault(f))?;
                    facet.docs.push(doc);
                }
            }
            if among > 1 && i == among - 1 {
                secantus_core::memlimit::count_sorted_since_again(before);
            }
        }
        // `{<name>: [<document>, ...], ...}`
        let mut out = vec![0; 4];
        for facet in facets {
            out.push(4);
            out.extend_from_slice(facet.name.as_bytes());
            out.push(0);
            let list = out.len();
            out.extend_from_slice(&[0; 4]);
            for (i, doc) in facet.docs.into_iter().enumerate() {
                out.push(3);
                out.extend_from_slice(i.to_string().as_bytes());
                out.push(0);
                out.extend_from_slice(&doc);
            }
            out.push(0);
            let len = (out.len() - list) as i32;
            out[list..list + 4].copy_from_slice(&len.to_le_bytes());
        }
        out.push(0);
        let len = out.len() as i32;
        out[..4].copy_from_slice(&len.to_le_bytes());
        Ok(out)
    }

    /// What the unions `ahead` of a `$facet` of `pipelines`, which took
    /// `input` documents, count for it.
    fn facets_read(&self, pipelines: &[(&str, &[Bson])], input: usize, ahead: &mut [Op]) {
        let mut open = (0, 0);
        let mut last = None;
        for op in ahead.iter() {
            match &op.kind {
                Kind::Union { examined, end, .. } => {
                    open.0 += examined.0;
                    open.1 += examined.1;
                    last = (*end == End::Counted).then_some(*examined);
                }
                Kind::Blocking { .. } | Kind::Facet { .. } => last = None,
                _ => {}
            }
        }
        let pipelines: Vec<&[Bson]> = pipelines.iter().map(|(_, stages)| *stages).collect();
        if crate::union_reads::Tally::over(open, last).facet(&pipelines, input) {
            for op in ahead {
                if let Kind::Union { examined, .. } = &mut op.kind {
                    *examined = (0, 0);
                }
            }
            self.ran.closed.set(true);
        }
    }

    /// Give every facet the whole input, each up to its first blocking stage:
    /// which of them finds first that there is no more, and goes on. With how
    /// many documents that was.
    fn feed(
        &mut self,
        facets: &mut [Facet],
        used: &mut usize,
        reads: Option<&BTreeSet<String>>,
        ahead: &mut [Op],
    ) -> R<(usize, usize)> {
        let storage = self.storage;
        let among = facets.len();
        let mut sides = Vec::with_capacity(facets.len());
        for facet in facets.iter_mut() {
            let Pipe {
                env,
                stages,
                ops,
                ran,
                ..
            } = &mut facet.pipe;
            let at = (&*env, &stages[..], &*ran);
            let (before, from) = ops.split_at_mut(facet.blocks);
            sides.push((at, before, from.first_mut(), &mut facet.docs));
        }
        let cx = |(env, stages, ran), given| Cx {
            env,
            stages,
            ran,
            storage,
            source: None,
            given,
            more: true,
        };
        let mut orders = Vec::with_capacity(sides.len());
        for (at, _, block, _) in &sides {
            orders.push(match block {
                Some(op) => cx(*at, None).order(op.at.start, None, op.sbe)?,
                None => Order::None,
            });
        }
        let compares: Vec<_> = orders
            .iter()
            .map(|order| move |a: &[Bson], b: &[Bson]| order.compare(a, b))
            .collect();
        let mut intakes = Vec::with_capacity(sides.len());
        for ((side, order), compare) in sides.iter().zip(&orders).zip(&compares) {
            let (at, _, block, _) = side;
            intakes.push(match block {
                Some(op) => {
                    let stage = &at.1[op.at.start];
                    Some(cx(*at, None).intake(stage, order, compare)?)
                }
                None => None,
            });
        }
        // What a window that sorts nothing is given.
        let mut held: Vec<VecDeque<Document>> = sides.iter().map(|_| VecDeque::new()).collect();
        // mongod reads 100 MB of input at a time, and each facet in turn
        // takes all of it; the last to have done so reads the next, and is
        // the first to take that. Which of two errors is met first goes by
        // that, and how large the document says it has grown.
        let mut turns: Vec<usize> = (0..among).collect();
        // Past its `$limit`, so that no more input can add to its answer.
        let mut done = vec![false; among];
        let mut given = 0;
        let mut input = 0;
        let mut sizes: Vec<Vec<usize>> = sides.iter().map(|_| Vec::new()).collect();
        let mut failed: Option<CommandError> = None;
        let mut over = false;
        // What did not go into the last 100 MB.
        let mut rest = None;
        loop {
            let chunk = match rest.take() {
                None => self.pull(ahead)?,
                rest => rest,
            };
            let mut ended = chunk.is_none();
            if let Some(whole) = chunk {
                let chunk;
                (chunk, rest) = whole.upto(&mut given, reads)?;
                input += chunk.len();
                let mut chunk = Some(chunk);
                let mut behind = turns.len();
                for (nth, &i) in turns.iter().enumerate() {
                    if done[i] {
                        continue;
                    }
                    let (at, before, block, docs) = &mut sides[i];
                    let _nested = crate::foreign_reads::nested();
                    let given = if nth + 1 == turns.len() {
                        chunk.take()
                    } else {
                        chunk.clone()
                    };
                    let mut cx = cx(*at, given);
                    let mut fed = || -> R<()> {
                        while let Some(chunk) = cx.pull(before)? {
                            match (block.as_ref(), &mut intakes[i]) {
                                (Some(op), Some(Intake::Passes)) => {
                                    held[i].extend(cx.decoded(chunk, op.reads.as_ref())?.0);
                                }
                                (Some(op), Some(intake)) => {
                                    let stage = &at.1[op.at.start];
                                    cx.take(intake, chunk, stage, op.reads.as_ref(), None, None)?;
                                }
                                _ => {
                                    for (doc, size) in cx.listed(chunk)? {
                                        sizes[i].push(size);
                                        *used += size;
                                        over |= secantus_core::memlimit::facet_fits(*used).is_err();
                                        if !over {
                                            docs.push(doc);
                                        }
                                    }
                                }
                            }
                        }
                        Ok(())
                    };
                    if let Err(e) = fed() {
                        failed = Some(e);
                        done[i] = true;
                        behind = nth + 1;
                        break;
                    }
                    done[i] = before
                        .iter()
                        .any(|op| matches!(op.kind, Kind::Page { limit: Some(0), .. }));
                }
                // Those behind one that failed take no more.
                turns.truncate(behind);
            }
            // mongod reads on past the last `$limit`, for what it examines
            // (measured 8.2.11, 2027-01-01).
            if !ended && failed.is_none() && done.iter().all(|done| *done) {
                input += rest.take().map_or(0, |rest| rest.len());
                while let Some(chunk) = self.pull(ahead)? {
                    input += chunk.len();
                }
                ended = true;
            }
            if ended || given >= FACET_BUFFER {
                if over {
                    let mut sum = *used - sizes.iter().flatten().sum::<usize>();
                    for size in turns.iter().flat_map(|&i| &sizes[i]) {
                        sum += size;
                        secantus_core::memlimit::facet_fits(sum).map_err(|f| self.fault(f))?;
                    }
                }
                if let Some(e) = failed {
                    return Err(e);
                }
                if given > 0 {
                    let last = turns[turns.len() - 1];
                    turns = (last..among).chain(0..last).collect();
                }
                if ended {
                    break;
                }
                turns.retain(|&i| !done[i]);
                given = 0;
                sizes.iter_mut().for_each(Vec::clear);
            }
        }
        let mut taken = Vec::with_capacity(sides.len());
        for (i, ((at, _, block, _), intake)) in sides.iter().zip(intakes).enumerate() {
            let before = secantus_core::memlimit::sorted_so_far();
            taken.push(match (block, intake) {
                (Some(op), Some(intake)) => {
                    Some(cx(*at, None).taken(intake, op.at.clone(), None)?)
                }
                _ => None,
            });
            // mongod counts the last of two or more facets' sorts twice
            // (measured 8.2.11, RM-1086).
            if among > 1 && i == among - 1 {
                secantus_core::memlimit::count_sorted_since_again(before);
            }
        }
        drop(compares);
        for (((side, taken), order), held) in sides.iter_mut().zip(taken).zip(orders).zip(held) {
            let (side, _, Some(op), _) = side else {
                continue;
            };
            let at = op.at.start;
            if let (Some(taken), Kind::Blocking { made, .. }) = (taken, &mut op.kind) {
                let mut now = cx(*side, None).made(taken, order, at);
                if let Made::Window(_, Input::Ahead(from)) = &mut now {
                    *from = held;
                }
                *made = Some(now);
            }
        }
        Ok((turns[0], input))
    }

    /// `chunk` as a facet lists it, each document with what it adds to the
    /// one it goes into.
    fn listed(&self, chunk: Chunk) -> R<Vec<(Vec<u8>, usize)>> {
        let (mut docs, _) = self.decoded(chunk, None)?;
        engine::drop_metadata(&mut docs);
        let mut out = Vec::with_capacity(docs.len());
        for doc in docs {
            let mut blob = Vec::new();
            secantus_core::bsondoc::write(&doc, &mut blob)
                .map_err(|e| self.fault(Fallback::mongo(1, e.to_string())))?;
            out.push((blob, secantus_core::memlimit::document_size(&doc)));
        }
        Ok(out)
    }
}

/// `internalQueryFacetBufferSizeBytes`: how much of its input a `$facet`
/// hands its pipelines at a time.
const FACET_BUFFER: usize = 100 << 20;

impl Chunk {
    fn len(&self) -> usize {
        match self {
            Chunk::Raw(blobs) => blobs.len(),
            Chunk::Docs(docs, _) => docs.len(),
        }
    }

    /// The first of its documents, of which it reads `reads`: those it takes
    /// for `given` to pass 100 MB, and those left. mongod sizes each as it
    /// comes.
    fn upto(
        mut self,
        given: &mut usize,
        reads: Option<&BTreeSet<String>>,
    ) -> R<(Chunk, Option<Chunk>)> {
        use secantus_core::memlimit::{document_size, fields_size, DOCUMENT_OVERHEAD};
        let of = |doc: &Document| match reads {
            Some(fields) => fields_size(doc, fields),
            None => document_size(doc),
        };
        if let (Chunk::Raw(blobs), Some(fields)) = (&mut self, reads) {
            let docs = crate::util::decode_docs_minimal(std::mem::take(blobs), fields)?;
            self = Chunk::Docs(docs, None);
        }
        let mut taken = 0;
        let mut takes = |size| {
            let more = *given < FACET_BUFFER;
            if more {
                *given += size;
                taken += 1;
            }
            more
        };
        match &self {
            Chunk::Raw(blobs) => {
                for blob in blobs {
                    if !takes(blob.len() + DOCUMENT_OVERHEAD) {
                        break;
                    }
                }
            }
            Chunk::Docs(docs, stores) => {
                for (i, doc) in docs.iter().enumerate() {
                    let size = match stores.as_ref().and_then(|s| s.get(i)) {
                        Some(store) => store.approximate(),
                        None => of(doc),
                    };
                    if !takes(size) {
                        break;
                    }
                }
            }
        }
        let rest = match &mut self {
            Chunk::Raw(blobs) => Chunk::Raw(blobs.split_off(taken)),
            Chunk::Docs(docs, stores) => Chunk::Docs(
                docs.split_off(taken),
                stores.as_mut().map(|s| s.split_off(taken)),
            ),
        };
        Ok((self, (rest.len() > 0).then_some(rest)))
    }
}

/// What a blocking stage's intake came to, without its order.
enum Taken {
    Nothing,
    Sorted(Sorted),
    Counted((Sorted, usize)),
    Made(Made),
}

/// A refusal by the sort of a query's plan (`leading`) or by a stage's own.
fn of_plan(f: Fallback, leading: Option<(bool, bool)>) -> Fallback {
    match leading {
        Some(_) => secantus_core::sorter::plan_refused(f),
        None => f,
    }
}

/// Whether the documents of `from`, or of the collection a view of that name
/// reads, come to more than `most` bytes, and [`Nested`] can read them.
pub(crate) fn outgrows(storage: &dyn Storage, db: &str, from: &str, most: usize) -> R<bool> {
    if crate::explain::checking() {
        return Ok(false);
    }
    let (base, stages) = crate::aggregate::resolve_view(storage, db, from, Vec::new())?;
    if crate::ts_store::layout_of(storage, db, &base).is_some()
        || crate::text_pipeline::searches(&stages)
    {
        return Ok(false);
    }
    let sizes = storage
        .collection_sizes(db, &base)
        .map_err(crate::util::command_error)?;
    Ok(usize::try_from(sizes.data_size).is_ok_and(|n| n > most))
}

/// Where the `$sort` is that the plan of the read under `stages` runs: the
/// first stage but for `$match`es.
pub(crate) fn plan_sort_at(stages: &[Bson]) -> Option<usize> {
    let at = stages.iter().position(|s| name_of(s) != "$match")?;
    (name_of(&stages[at]) == "$sort").then_some(at)
}

/// A pipeline inside a stage of another, over a collection too large to hold.
pub(crate) struct Nested {
    pipe: Pipe,
    read: Reading,
    /// Its query's plan is a candidate on trial.
    pub(crate) trial: bool,
    /// What it examines is the command's too ([`crate::foreign_reads`]).
    counts: bool,
    /// Its database, and what its query found in the plan cache: put back if
    /// its sort is refused on trial.
    noted: Option<(String, crate::agg_stream::Noted)>,
    /// What the scan of an index examines that answers its `$group`, in
    /// place of what this read of the documents does.
    grouped: Option<(i64, i64)>,
}

impl Nested {
    /// `stages` over the documents of `from` (a collection or a view) that
    /// match `filter`. `counts`: mongod counts what it examines.
    pub(crate) fn open(
        storage: &dyn Storage,
        (db, from): (&str, &str),
        filter: &Document,
        stages: &[Bson],
        vars: &Vars,
        collation: Option<&Collation>,
        counts: bool,
    ) -> R<Nested> {
        let (base, mut all) = crate::aggregate::resolve_view(storage, db, from, Vec::new())?;
        if !filter.is_empty() {
            all.push(Bson::Document(bson::doc! { "$match": filter.clone() }));
        }
        all.extend_from_slice(stages);
        let ns = crate::aggregate::command_namespace(db);
        let read_error = |e| crate::util::read_error_on_namespace(e, "aggregate", &ns);
        let env = |base: String| Env {
            db: db.to_string(),
            coll: base,
            ns: ns.clone(),
            vars: vars.clone(),
            collation: collation.cloned(),
            command: Document::new(),
            budgets: secantus_core::memlimit::budgets(),
            facet: None,
        };
        let reading = |docs: Vec<Vec<u8>>, stream: Option<Box<Stream>>, (keys, examined)| Reading {
            docs: docs.into(),
            ended: stream.is_none(),
            stream,
            sbe: false,
            ns: ns.clone(),
            keys,
            examined,
        };
        let nested = |pipe: Pipe, read: Reading| Nested {
            pipe,
            read,
            trial: false,
            counts,
            noted: None,
            grouped: None,
        };
        let front = Self::sorted_front(storage, (db, &base), &all, vars, collation);
        if let Some((counted, sort_at)) = front.map_err(read_error)? {
            all.drain(..sort_at);
            // What the sort takes in: the read's documents where they
            // outgrew what is held, or the held ones, not yet sorted.
            let (docs, blocking) = match counted.sort_input {
                Some(input) if counted.rest.is_none() => (input, true),
                _ => (counted.docs, counted.unsorted),
            };
            let examined = (counted.keys_examined, counted.docs_examined);
            return Ok(nested(
                Pipe::new(env(base), &all, Some((blocking, false)), counted.project),
                reading(docs, counted.rest, examined),
            ));
        }
        // What the planner sees of the stages is not how each is run.
        let marked = |s: &Bson| name_of(s) == secantus_core::sbe::ENGINE_STAGE;
        let whole: Vec<Bson> = all.iter().filter(|s| !marked(s)).cloned().collect();
        let whole = crate::explain::hoist::hoist_runnable(&whole);
        let grouped = counts
            .then(|| {
                let over = (db, base.as_str());
                crate::foreign_reads::grouped_by_an_index(storage, over, &whole, vars, collation)
            })
            .flatten();
        let query = crate::explain::pipeline_canonical(&base, &whole);
        // A collation decides only what a filter matches.
        let comparing = collation.filter(|_| !query.filter.is_empty());
        let front = Self::planned_front(storage, (db, &base), &whole, &query, vars, comparing);
        let (docs, stream, examined) = match front.map_err(read_error)? {
            Some(counted) => {
                // Its documents have only the fields the stages behind the
                // filter read, which is done with.
                if !all.iter().any(marked) {
                    all = whole;
                }
                let filters = all
                    .iter()
                    .filter(|s| !marked(s))
                    .take_while(|s| name_of(s) == "$match")
                    .count();
                let mut left = filters;
                all.retain(|s| {
                    let drop = left > 0 && !marked(s);
                    left -= usize::from(drop);
                    !drop
                });
                let examined = (counted.keys_examined, counted.docs_examined);
                (counted.docs, counted.rest, examined)
            }
            None => {
                let docs = storage
                    .find_collated(db, &base, &query.filter, None, None, comparing, vars)
                    .map_err(read_error)?;
                let found = docs.len() as i64;
                (docs, None, (found, found))
            }
        };
        let mut nested = nested(
            Pipe::new(env(base), &all, None, None),
            reading(docs, stream, examined),
        );
        nested.grouped = grouped;
        Ok(nested)
    }

    /// The read of a pipeline that begins with no `$sort`, by the plan of
    /// its `query`: its filter, the fields it reads and the order a leading
    /// `$setWindowFields` asks for, where an index has it.
    fn planned_front(
        storage: &dyn Storage,
        (db, base): (&str, &str),
        whole: &[Bson],
        query: &crate::explain::PipelineQuery,
        vars: &Vars,
        collation: Option<&Collation>,
    ) -> Result<Option<crate::explain::order::Counted>, crate::storage::StorageError> {
        use crate::explain::{order, Node};
        let projection = query.projection.as_ref();
        let limit = match query.limit {
            0 => 0,
            n => query.skip.saturating_add(n),
        };
        let ask = |sort| order::Ask {
            db,
            coll: base,
            filter: &query.filter,
            sort,
            hint: None,
            collation,
            vars,
            limit,
            asked: crate::near::Asked {
                skip: query.skip,
                limit: query.limit,
                sort,
                projection,
                pipeline: true,
                no_fields: crate::explain::pipeline_reads_no_field(
                    storage, db, base, whole, None, collation,
                ),
                ..Default::default()
            },
        };
        let behind = whole.iter().position(|s| name_of(s) != "$match");
        let window = behind
            .and_then(|at| crate::aggregate::window_sort(&whole[at..]).flatten())
            .filter(|sort| limit == 0 && query.skip == 0 && order::plain_sort(sort));
        if let Some(window) = &window {
            let flags = order::StreamFlags {
                sorts_documents: true,
                ..Default::default()
            };
            let plan =
                order::stream_plan(storage, &ask(Some(window)), 0, 0, projection, false, flags)?;
            if plan.is_some_and(|plan| !matches!(plan.without_paging(), Node::Sort { .. })) {
                return order::find_counted(storage, &ask(Some(window)), projection, false, true);
            }
        }
        order::find_counted(storage, &ask(None), projection, false, true)
    }

    /// It is a `$lookup`'s query on `db`, whose plan is on `trial`.
    pub(crate) fn noted(&mut self, db: &str, trial: bool, noted: crate::agg_stream::Noted) {
        self.trial = trial;
        self.noted = Some((db.to_string(), noted));
    }

    /// The read of a pipeline that begins with a `$sort`, behind any
    /// `$match`es: the sort is its plan's, over whole documents. With where
    /// the `$sort` is; `None` when there is none, or no stream runs its plan.
    fn sorted_front(
        storage: &dyn Storage,
        (db, base): (&str, &str),
        all: &[Bson],
        vars: &Vars,
        collation: Option<&Collation>,
    ) -> Result<Option<(crate::explain::order::Counted, usize)>, crate::storage::StorageError> {
        let Some(at) = plan_sort_at(all) else {
            return Ok(None);
        };
        let front = crate::explain::pipeline_canonical(base, all);
        let Some(sort) = front.sort.as_ref() else {
            return Ok(None);
        };
        let limit = match front.limit {
            0 => 0,
            n => front.skip.saturating_add(n),
        };
        let counted = crate::explain::order::find_counted(
            storage,
            &crate::explain::order::Ask {
                db,
                coll: base,
                filter: &front.filter,
                sort: Some(sort),
                hint: None,
                collation,
                vars,
                limit,
                asked: crate::near::Asked {
                    skip: front.skip,
                    limit: front.limit,
                    sort: Some(sort),
                    projection: front.projection.as_ref(),
                    pipeline: true,
                    ..Default::default()
                },
            },
            front.projection.as_ref(),
            true,
            true,
        );
        match counted {
            Err(e @ crate::storage::StorageError::Planner { .. }) => Err(e),
            // What the read refuses is the pipeline's to report.
            Err(_) => Ok(None),
            Ok(counted) => Ok(counted.map(|counted| (counted, at))),
        }
    }

    fn chunk(&mut self, storage: &dyn Storage) -> R<Option<Chunk>> {
        let _trial = secantus_core::sorter::on_trial(self.trial);
        let read = &mut self.read;
        let chunk = self
            .pipe
            .next_nested(storage, &mut |storage| read.next(storage, None));
        let examined = (
            std::mem::take(&mut self.read.keys),
            std::mem::take(&mut self.read.examined),
        );
        // All of it with the first documents, which the group waits for.
        let examined = match &mut self.grouped {
            Some(grouped) => std::mem::take(grouped),
            None => examined,
        };
        if self.counts {
            crate::foreign_reads::note(examined.0, examined.1);
        }
        chunk.map_err(|e| match self.noted.take() {
            Some((db, noted)) => noted.refused(storage, &db, self.trial, e),
            None => e,
        })
    }

    pub(crate) fn next(&mut self, storage: &dyn Storage) -> R<Option<Vec<Document>>> {
        Ok(match self.chunk(storage)? {
            None => None,
            Some(Chunk::Docs(docs, _)) => Some(docs),
            Some(Chunk::Raw(blobs)) => Some(crate::util::decode_docs(blobs)?),
        })
    }

    /// [`Self::next`], as BSON.
    pub(crate) fn next_raw(&mut self, storage: &dyn Storage) -> R<Option<Vec<Vec<u8>>>> {
        Ok(match self.chunk(storage)? {
            None => None,
            Some(Chunk::Docs(docs, _)) => Some(crate::util::encode_docs(docs)?),
            Some(Chunk::Raw(blobs)) => Some(blobs),
        })
    }
}

/// The documents a `$unionWith` adds.
pub(crate) enum Union {
    Held(Vec<Document>),
    Nested(Box<Nested>),
}

impl Union {
    pub(crate) fn next(&mut self, storage: &dyn Storage) -> R<Option<Vec<Document>>> {
        match self {
            Union::Held(docs) => Ok((!docs.is_empty()).then(|| std::mem::take(docs))),
            Union::Nested(nested) => {
                let _sub = crate::aggregate::in_union();
                nested.next(storage)
            }
        }
    }
}

/// A cursor over a [`Pipe`] that reads its collection through the plan
/// mongod's planner chose.
pub(crate) struct PipeCursor {
    pub pipe: Pipe,
    pub read: Reading,
    pub summary: Option<String>,
    /// The collection the cursor reads was dropped, or an index its plan
    /// reads: mongod's 175 message.
    pub gone: Option<String>,
    /// What the stages up to the first that waits examine, counted apart
    /// from this run of them ([`crate::union_reads::cut_short`]).
    pub counted: Option<Examined>,
}

/// A plan's read, part of it made.
pub(crate) struct Reading {
    /// Read already, and not yet pulled.
    pub docs: VecDeque<Vec<u8>>,
    pub stream: Option<Box<Stream>>,
    pub ended: bool,
    pub sbe: bool,
    pub ns: String,
    /// What was examined since the last batch.
    pub keys: i64,
    pub examined: i64,
}

/// The next [`CHUNK`] of the documents read.
pub(crate) fn chunk_of(read: &mut VecDeque<Vec<u8>>) -> Vec<Vec<u8>> {
    let (mut out, mut bytes) = (Vec::new(), 0);
    while bytes < CHUNK {
        let Some(blob) = read.pop_front() else {
            break;
        };
        bytes += blob.len();
        out.push(blob);
    }
    out
}

impl Reading {
    fn next(&mut self, storage: &dyn Storage, gone: Option<&str>) -> R<Option<Vec<Vec<u8>>>> {
        if !self.docs.is_empty() {
            return Ok(Some(chunk_of(&mut self.docs)));
        }
        /// How much is read before the plan gives up its place.
        const READ: usize = 8 * CHUNK;
        /// How many keys that stand for documents.
        const KEYS: usize = 10_000;
        while !self.ended {
            if let Some(reason) = gone {
                return Err(CommandError::new(175, "QueryPlanKilled", reason));
            }
            let Some(stream) = self.stream.as_mut() else {
                break;
            };
            let _engine = secantus_core::sbe::enter(self.sbe);
            let keys = stream.counts_keys();
            let mut read = stream
                .next_batch(storage, if keys { KEYS } else { 0 }, READ)
                .map_err(|e| crate::util::read_error_on_namespace(e, "aggregate", &self.ns))?;
            if keys {
                let counted = read.docs.len();
                read.docs = vec![crate::explain::stream::EMPTY.to_vec(); counted];
            }
            self.keys += read.keys_examined;
            self.examined += read.docs_examined;
            self.ended = read.exhausted;
            if !read.docs.is_empty() {
                self.docs = read.docs.into();
                return Ok(Some(chunk_of(&mut self.docs)));
            }
        }
        Ok(None)
    }
}

impl StreamCursor for PipeCursor {
    fn next_batch(
        &mut self,
        storage: &dyn Storage,
        want: usize,
        max_bytes: usize,
    ) -> R<StreamedBatch> {
        let (read, gone) = (&mut self.read, self.gone.as_deref());
        let (docs, exhausted) = self.pipe.next_batch(
            storage,
            &mut |storage| read.next(storage, gone),
            want,
            max_bytes,
        )?;
        let read = (
            std::mem::take(&mut self.read.keys),
            std::mem::take(&mut self.read.examined),
        );
        let (keys_examined, docs_examined) = match &mut self.counted {
            Some(counted) => std::mem::take(counted),
            None => read,
        };
        Ok(StreamedBatch {
            docs,
            exhausted,
            keys_examined,
            docs_examined,
        })
    }

    fn plan_summary(&self) -> Option<String> {
        self.summary.clone()
    }

    fn originating_command(&self) -> Document {
        self.pipe.env.command.clone()
    }

    fn source_gone(&mut self, reason: &str) -> bool {
        self.gone = Some(reason.to_string());
        true
    }

    fn has_sort_stage(&self) -> bool {
        self.pipe.sorted()
    }

    fn locks_internally(&self) -> bool {
        true
    }
}

/// An `aggregate` whose read outgrew what is held whole.
pub(crate) struct Large<'a> {
    pub command: &'a Document,
    pub ns: &'a str,
    /// The collection or view the command names.
    pub asked: &'a str,
    /// The read, as it was planned.
    pub read: &'a crate::explain::order::Ask<'a>,
    /// What goes on with it, and what it returned so far.
    pub stream: Box<Stream>,
    pub counted: crate::explain::order::Counted,
    pub sbe: bool,
    pub uses: crate::explain::order::Uses<'a>,
    pub stages: &'a [Bson],
    pub leading: Option<(bool, bool)>,
    pub batch_size: i64,
    /// What the stages up to the first that waits examine, where a `$limit`
    /// cuts a union among them short.
    pub ahead: Option<(Examined, Ahead)>,
}

/// Run a large pipeline for its first batch, and register its cursor.
pub(crate) fn open(ctx: &mut crate::CommandContext, large: Large) -> R<Document> {
    let storage = ctx
        .storage
        .clone()
        .ok_or_else(|| CommandError::new(1, "InternalError", "no storage configured"))?;
    let (read, counted) = (large.read, large.counted);
    // The plan's first read uses its indexes once (RM-966).
    let indexes = crate::explain::order::count_index_use(storage.as_ref(), read, large.uses)
        .unwrap_or_else(|| crate::explain::order::plan_indexes(storage.as_ref(), read));
    let env = Env {
        db: read.db.to_string(),
        coll: read.coll.to_string(),
        ns: large.ns.to_string(),
        vars: read.vars.clone(),
        collation: read.collation.cloned(),
        command: large.command.clone(),
        budgets: crate::aggregate::budgets_of(ctx),
        facet: None,
    };
    let mut pipe = Pipe::new(env, large.stages, large.leading, counted.project);
    if let Some((_, ahead)) = large.ahead {
        pipe.unions_counted(ahead);
    }
    let cursor = PipeCursor {
        pipe,
        read: Reading {
            docs: counted.docs.into(),
            stream: Some(large.stream),
            ended: false,
            sbe: large.sbe,
            ns: large.ns.to_string(),
            keys: counted.keys_examined,
            examined: counted.docs_examined,
        },
        summary: counted
            .summary
            .or_else(|| crate::explain::summary::plan_summary(large.command, ctx)),
        gone: None,
        counted: large.ahead.map(|(examined, _)| examined),
    };
    let cursor_reads = (
        (large.asked != read.coll).then(|| format!("{}.{}", read.db, read.coll)),
        indexes,
    );
    begin(
        ctx,
        storage,
        cursor,
        large.ns,
        large.batch_size,
        cursor_reads,
    )
}

/// An `aggregate` over documents held, whose stages make too much of them.
pub(crate) struct Expanded<'a> {
    pub command: &'a Document,
    pub ns: &'a str,
    pub coll: &'a str,
    pub vars: Vars,
    pub collation: Option<Collation>,
    pub docs: Vec<Vec<u8>>,
    pub stages: &'a [Bson],
    pub leading: Option<(bool, bool)>,
    pub batch_size: i64,
    /// The unions ahead of the first stage that waits are counted.
    pub unions_counted: Option<Ahead>,
}

/// Run it for its first batch, and register its cursor. What it read is
/// counted already.
pub(crate) fn open_held(ctx: &mut crate::CommandContext, held: Expanded) -> R<Document> {
    let storage = ctx
        .storage
        .clone()
        .ok_or_else(|| CommandError::new(1, "InternalError", "no storage configured"))?;
    let env = Env {
        db: ctx.db_name.clone(),
        coll: held.coll.to_string(),
        ns: held.ns.to_string(),
        vars: held.vars,
        collation: held.collation,
        command: held.command.clone(),
        budgets: crate::aggregate::budgets_of(ctx),
        facet: None,
    };
    let mut pipe = Pipe::new(env, held.stages, held.leading, None);
    if let Some(ahead) = held.unions_counted {
        pipe.unions_counted(ahead);
    }
    let cursor = PipeCursor {
        pipe,
        read: Reading {
            docs: held.docs.into(),
            stream: None,
            ended: true,
            sbe: false,
            ns: held.ns.to_string(),
            keys: 0,
            examined: 0,
        },
        summary: crate::explain::summary::plan_summary(held.command, ctx),
        gone: None,
        counted: None,
    };
    begin(
        ctx,
        storage,
        cursor,
        held.ns,
        held.batch_size,
        (None, Vec::new()),
    )
}

/// The first batch of `cursor`, and the cursor registered with what it reads:
/// the collection when `ns` is a view of it, and its plan's indexes.
fn begin(
    ctx: &mut crate::CommandContext,
    storage: std::sync::Arc<dyn Storage>,
    mut cursor: PipeCursor,
    ns: &str,
    batch_size: i64,
    (reads, indexes): (Option<String>, Vec<String>),
) -> R<Document> {
    let batch = cursor.next_batch(
        storage.as_ref(),
        batch_size.max(0) as usize,
        crate::MAX_GETMORE_BATCH_BYTES,
    )?;
    let (summary, has_sort_stage) = (cursor.summary.clone(), cursor.has_sort_stage());
    let cursor_id = if batch.exhausted {
        0
    } else {
        let reading = !cursor.read.ended;
        let cursors = ctx.cursors()?;
        let id = cursors.register_stream(ns, Box::new(cursor)).map_err(|e| {
            CommandError::new(1, "InternalError", format!("cursor registry: {e:?}"))
        })?;
        if let Some(reads) = reads {
            cursors.set_reads(id, &reads);
        }
        if reading && !indexes.is_empty() {
            cursors.set_plan_indexes(id, indexes);
        }
        id
    };
    ctx.pending_batch = Some(crate::PendingBatch {
        batch_field: "firstBatch",
        batch: batch.docs,
    });
    ctx.exec_stats = Some(crate::ExecStats {
        keys_examined: batch.keys_examined,
        docs_examined: batch.docs_examined,
        cursor_id,
        exhausted: batch.exhausted,
        plan_summary: summary,
        has_sort_stage,
        ..Default::default()
    });
    Ok(bson::doc! {
        "cursor": { "id": Bson::Int64(cursor_id), "ns": ns },
        "ok": 1.0,
    })
}
