//! `$sort`, `$group`, `$bucketAuto` and `$setWindowFields` over an input that is pulled a few documents at a
//! time, as mongod's stages pull theirs: what they hold follows the stage's
//! memory budget, never the input's size. [`crate::aggregate`]'s own stages
//! take their whole input at once, and serve the inputs small enough to be
//! held.

use std::cmp::Ordering;
use std::collections::BTreeSet;

use bson::{Bson, Document};

use crate::aggregate::SortPlan;
pub use crate::aggregate::WindowSort;
use crate::docstore::Stored;
use crate::fallback::Fallback;
pub use crate::group::{
    bucket_stages, gkey, BucketAuto, Bucketing, Buckets, GKey, Grouping, Groups,
};
pub use crate::pages::Pages;
use crate::recordid::RecordId;
use crate::sorter::{Body, Sizing, SortKeys, SortSource, Sorted, Sorter};
pub use crate::windowfields::Windowed;

type R<T> = Result<T, Fallback>;

/// A blocking sort: which of mongod's sorters runs it, and what that holds
/// of each document.
pub struct Sort {
    keys: SortKeys,
    spec: Bson,
    source: SortSource,
    fields: Option<BTreeSet<String>>,
    added: Option<BTreeSet<String>>,
    made: Option<BTreeSet<String>>,
    beside: Option<BTreeSet<String>>,
    limit: Option<usize>,
    /// The sort attaches its key to each document, which it counts.
    keys_documents: bool,
    /// The `$group` the slot-based engine ran right before it.
    group: Option<Bson>,
    after_group: bool,
}

/// One document of a sort's answer.
pub enum Row {
    /// As the BSON it was given as.
    Raw(Vec<u8>),
    Doc(Document),
    /// A document read at a RecordId.
    Read(Vec<u8>, RecordId),
}

impl Sort {
    /// The `$sort` at `at` of `pipeline`, whose stages before it have run.
    /// `leading` as [`crate::aggregate::leading_sort`] takes it; `sbe`: the
    /// slot-based engine runs the stage. `None`: an index gave the order.
    pub fn of_stage(
        pipeline: &[Bson],
        at: usize,
        leading: Option<(bool, bool)>,
        sbe: bool,
    ) -> R<Option<Sort>> {
        let spec = pipeline[at]
            .as_document()
            .and_then(|d| d.get("$sort"))
            .ok_or(Fallback::Defer)?;
        let before = &pipeline[..at];
        let plan = SortPlan::of(spec, before, &pipeline[at + 1..], &[], leading, sbe);
        let keys_documents = plan.keys_documents();
        let Some(source) = plan.source else {
            return Ok(None);
        };
        let after_group = source == SortSource::Stored && crate::aggregate::after_sbe_group(before);
        Ok(Some(Sort {
            keys: SortKeys::of(spec)?,
            spec: spec.clone(),
            source,
            fields: plan.fields,
            added: plan.added,
            made: plan.made,
            beside: plan.beside,
            limit: plan.limit,
            keys_documents,
            group: crate::aggregate::sbe_group_of(before)
                .filter(|_| after_group)
                .cloned(),
            after_group,
        }))
    }

    /// It sorts in a `$facet`, whose documents are of the fields all its
    /// pipelines read: `None`, all of them.
    pub fn in_facet(&mut self, reads: Option<BTreeSet<String>>) {
        self.fields = reads;
    }

    /// The query layer's blocking sort of documents. `members`: it holds
    /// each as the working-set member it was read in (a `default` sort).
    pub fn of_query(pattern: &Document, limit: Option<usize>, members: bool) -> R<Sort> {
        let spec = Bson::Document(pattern.clone());
        Ok(Sort {
            keys: SortKeys::of(&spec)?,
            spec,
            source: if members {
                SortSource::Member
            } else {
                SortSource::QueryLayer
            },
            fields: None,
            added: None,
            made: None,
            beside: None,
            limit,
            keys_documents: false,
            group: None,
            after_group: false,
        })
    }

    /// The slot-based engine's sort of the documents its scan reads, whose
    /// rows go to the stages `after`: each holds what they read.
    pub fn of_rows(pattern: &Document, limit: Option<usize>, after: &[Bson]) -> R<Sort> {
        let fields = crate::group::downstream_fields(after);
        Ok(Sort {
            source: SortSource::Sbe,
            beside: match &fields {
                None => crate::group::fields_beside_root(after),
                Some(_) => None,
            },
            fields,
            ..Sort::of_query(pattern, limit, false)?
        })
    }

    /// How it counts its documents.
    pub fn sizing(&self) -> Sizing<'_> {
        Sizing {
            made: self.made.as_ref(),
            source: self.source,
            fields: self.fields.as_ref(),
            budget: crate::memlimit::budgets().sort,
            added: self.added.as_ref(),
            sizes: None,
            beside: self.beside.as_ref(),
        }
    }

    /// Whether it takes a document's BSON as it was read.
    pub fn takes_raw(&self) -> bool {
        self.source == SortSource::QueryLayer
    }

    /// Whether what it counts of a document is the storage the stages before
    /// it left the document in ([`Sorting::add`]'s `stores`).
    pub fn counts_storage(&self) -> bool {
        matches!(
            self.source,
            SortSource::Stored | SortSource::Modified | SortSource::Unwound
        ) && !self.after_group
    }

    pub fn compare(&self, a: &[Bson], b: &[Bson]) -> Ordering {
        self.keys.cmp(a, b)
    }
}

/// The top-level fields `stages` read of the documents they are given; `None`:
/// all of them.
pub fn fields_read(stages: &[Bson]) -> Option<BTreeSet<String>> {
    crate::group::downstream_fields(stages)
}

/// The storage of `docs`, the groups the classic `$group` by `spec` made.
pub fn group_stores(spec: &Bson, docs: &[Document]) -> Vec<Stored> {
    crate::group::output_stores(spec, docs)
}

/// A [`Sort`] taking its input.
pub struct Sorting<'a> {
    sort: &'a Sort,
    sorter: Sorter<'a>,
}

impl<'a> Sorting<'a> {
    /// `cmp`: [`Sort::compare`] of `sort`.
    pub fn new(sort: &'a Sort, cmp: &'a dyn Fn(&[Bson], &[Bson]) -> Ordering) -> Sorting<'a> {
        Sorting {
            sort,
            sorter: Sorter::packing(cmp, sort.sizing(), sort.limit),
        }
    }

    /// Take `docs`, stored as `stores` says where the stages before kept it.
    pub fn add(&mut self, docs: Vec<Document>, stores: Option<Vec<Stored>>) -> R<()> {
        let sort = self.sort;
        let mut stores = stores.filter(|st| sort.counts_storage() && st.len() == docs.len());
        if sort.keys_documents {
            let st = stores.get_or_insert_with(|| {
                docs.iter()
                    .map(|d| {
                        Stored::read(match &sort.fields {
                            Some(f) => {
                                crate::memlimit::fields_size(d, f)
                                    - crate::memlimit::DOCUMENT_OVERHEAD
                            }
                            None => crate::memlimit::bson_len(d),
                        })
                    })
                    .collect()
            });
            for (s, d) in st.iter_mut().zip(&docs) {
                s.set_sort_key(sort.keys.of_doc(d)?);
            }
        }
        let sizes = match &stores {
            Some(st) => Some(st.iter().map(Stored::for_sorter).collect::<Vec<_>>()),
            None if sort.after_group => Some(crate::aggregate::sbe_group_sizes(
                &docs,
                &sort.spec,
                sort.group.as_ref(),
            )?),
            None => None,
        };
        for (at, doc) in docs.into_iter().enumerate() {
            let key = sort.keys.of_doc(&doc)?;
            self.sorter
                .add(key, Body::Doc(doc), sizes.as_ref().map(|s| s[at]))?;
        }
        Ok(())
    }

    /// Take a document as its BSON ([`Sort::takes_raw`]).
    pub fn add_raw(&mut self, blob: Vec<u8>) -> R<()> {
        let read = crate::bsondoc::fields(&blob, |k| self.sort.keys.reads(k))
            .map_err(|_| Fallback::Defer)?;
        self.sorter
            .add(self.sort.keys.of_doc(&read)?, Body::Raw(blob), None)
    }

    /// Take `doc`, whose BSON is `blob`, for the query layer's sort over a
    /// projection that makes `projected` of it: held as that where
    /// `as_projected`, else as it was read. It counts as that either way.
    pub fn add_projected(
        &mut self,
        doc: &Document,
        blob: Vec<u8>,
        projected: &Document,
        as_projected: bool,
    ) -> R<()> {
        let key = self.sort.keys.of_doc(doc)?;
        if as_projected {
            return self.sorter.add(key, Body::Doc(projected.clone()), None);
        }
        let size = crate::memlimit::bson_len(projected) + self.sort.source.overhead();
        self.sorter.add(key, Body::Raw(blob), Some(size))
    }

    /// Take a document read at `rid`, to be held as its member.
    pub fn add_member(&mut self, doc: &Document, rid: &RecordId) -> R<()> {
        self.sorter.add(
            self.sort.keys.of_doc(doc)?,
            Body::Raw(crate::sorter::rid_obj_member(doc, rid)?),
            Some(crate::sorter::rid_obj_size(doc)),
        )
    }

    pub fn finish(self) -> R<Sorted> {
        self.sorter.finish()
    }
}

impl Sort {
    /// The next document of `sorted`, which this sort gave.
    pub fn next(&self, sorted: &mut Sorted) -> R<Option<Row>> {
        let Some((_, body, _)) = sorted.next(&|a, b| self.keys.cmp(a, b))? else {
            return Ok(None);
        };
        Ok(Some(match body {
            Body::Doc(d) if self.source == SortSource::QueryLayer => {
                let mut bytes = Vec::new();
                crate::bsondoc::write(&d, &mut bytes).map_err(|_| Fallback::Defer)?;
                Row::Raw(bytes)
            }
            Body::Doc(d) => Row::Doc(d),
            Body::Raw(bytes) if self.source == SortSource::Member => {
                let (doc, rid) = crate::spill_file::rid_and_obj(&bytes).map_err(|e| {
                    Fallback::mongo(1, format!("the sort could not {}: {}", e.what, e.detail))
                })?;
                Row::Read(doc, rid)
            }
            Body::Raw(bytes) | Body::Packed(bytes, _) => Row::Raw(bytes),
        }))
    }
}
