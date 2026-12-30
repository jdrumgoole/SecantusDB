//! `secantus-core` — the pure-Rust operator engines of SecantusDB.
//!
//! This crate is **PyO3-free**. It ports the pure-Python operator engines
//! (`tasks/rust-rewrite-plan.md`) and operates entirely on `bson` values, with
//! no dependency on Python or CPython. That keeps it reusable: today the
//! `secantus-core-py` crate wraps it in a thin PyO3 layer to build the
//! `_secantus_core` extension (the `secantus-core` Python wheel); tomorrow a
//! standalone Rust `secantusdb` server can link the same engines directly.
//!
//! Ported so far: the six leaf engines (`sortkey`, `query::matches`,
//! `update::apply_update`, `expressions::evaluate`, `projection::apply_projection`,
//! `diff::compute_update_description`) plus the storage-independent aggregation
//! pipeline (`aggregate::apply_pipeline`). Each engine returns a "fall back to
//! Python" signal (`Fallback` / `Option::None` / `Result::Err`) for any construct
//! it can't reproduce byte-for-byte, so the two implementations never diverge —
//! they're parity-pinned by the `tests/test_rust_*_parity.py` suites.
//!
//! The Python/Rust boundary (the BSON "byte seam") and all GIL discipline live in
//! the sibling `secantus-core-py` crate, not here.

// Public API: the engines the PyO3 bindings (and a future standalone server)
// call directly.
pub mod absl_hash;
pub mod aggregate;
pub mod bounded_sort;
pub mod bsoncolumn;
pub mod bsondoc;
pub mod buckets;
pub mod collation;
pub mod deadline;
pub mod depth;
pub mod diff;
pub mod docstore;
mod elem_match_key;
pub mod expr_parse;
pub mod expressions;
pub mod fallback;
pub mod fts;
pub mod geo;
pub mod geohash2d;
pub mod geoorder;
pub mod geoshape;
pub mod heap;
pub mod hybrid;
pub mod index_keys;
pub mod keystring;
pub mod logtime;
pub mod memlimit;
pub mod oid;
pub mod passed;
pub mod process_memory;
pub mod projection;
pub mod pulled;
pub mod query;
pub mod rawstr;
pub mod recordid;
pub mod s2legacy;
pub mod sbe;
mod snappy;
pub mod sorter;
pub mod sortkey;
mod spill_file;
pub mod spill_table;
mod stl;
pub mod supervise;
pub(crate) mod timelib;
pub mod update;
pub mod vars;
pub mod viewdefs;
pub mod wildcard;

// Internal shared helpers — implementation details of the engines above, not
// part of the crate's public surface (kept crate-private so their deliberate
// `Result<_, ()>` "defer" signals stay internal rather than public API).
mod decimal;
pub use decimal::{decimal_as_exact_double, decimal_to_i64_exact, decimal_to_i64_saturating};
pub use group::accumulator_refusal;
mod densify;
mod explain;
pub mod expr_rewrite;
pub mod fill;
mod group;
mod group_spill;
pub mod hashed;
mod jsonschema;
mod numeric;
pub mod oplog_scan;
pub mod order;
mod pages;
mod paths;
mod regexutil;
mod sbe_hashagg;
mod summation;
mod tdigest;
mod tzdb;
mod windowfields;
pub use windowfields::{set_window_fields_spec_refusal, NO_SORT_KEY_FIELD, SORT_KEY_FIELD};

// Re-export the read-only dotted-path helpers (only) so the Rust storage layer's
// index-key builders can resolve `key_spec` fields against documents, mirroring
// how `secantus.storage` imports from `secantus.paths`. The module itself stays
// private — its `set_path` / `unset_path` use deliberate `Result<_, ()>` "defer"
// signals that shouldn't become public API (clippy::result_unit_err).
pub use paths::{
    all_values_at_path, ambiguous_sort_message, btree_keys, get_path, get_path_values, has_path,
    key_walk_refusal, parallel_arrays_message, sort_key_refusal, sort_path_values,
    sort_paths_meeting_arrays, BtreeKeys, KeyWalkRefusal, SortKeyRefusal, PARALLEL_ARRAYS_MESSAGE,
};
// mongod's two double renderings, needed by the command layer's stage
// echo as well as by this crate's value messages. The module stays
// private; only the two formatters are public.
pub use explain::{
    build_stage_tree, canonical_match, clause_rank, match_as_written, on_path, path_and_pred,
    residual_cmp, residual_key, type_codes,
};
pub use numeric::{format_double_g, format_double_spec};

// Re-export the `$group` field-reference pushdown (only) so the command layer
// can decode just the top-level fields a `$group` reads from wide documents
// ahead of the stage, instead of materializing every field. The `group` module
// itself stays private.
pub use group::{
    collect_fields as expression_fields, downstream_fields, percentile_spec,
    pipeline_prefix_fields, referenced_top_level_fields,
};
