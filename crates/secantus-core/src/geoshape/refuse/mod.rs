//! Which stored values a geo index refuses, and with what words, plus legacy
//! `$near` / `$nearSphere` / `$geoNear` centre parsing.
//!
//! Its behaviour is matched to a running `mongod` 8.2. The public
//! `geoshape::{sphere_key_problem, flat_key_problem, flat_centre_problem,
//! near_condition}` delegate to it. The only known divergences are a
//! documented set of degenerate multi-ring polygons (a hole edge lying along an
//! outer edge, or shared vertices on the equator / a meridian / axis lines).
//!
//! Do not "correct" this logic toward the host's query-side geo code; its
//! reference is a running `mongod` 8.2.

mod geom;
mod num;
// Rendering helper kept verbatim from the reference; its nested `format!` for a
// UUID is clearer left as written.
#[allow(clippy::format_in_format_args)]
mod textval;

pub mod flat;
// `!(x >= 0.0)` here is deliberate: it refuses NaN as well as a negative, which
// the spec requires and which `x < 0.0` would not do. Kept as written.
#[allow(clippy::neg_cmp_op_on_partial_ord)]
pub mod near;
// Kept verbatim from the reference: the explicit coordinate-range comparisons
// and index loops mirror the specification's own form.
#[allow(clippy::manual_range_contains, clippy::needless_range_loop)]
pub mod sphere;
