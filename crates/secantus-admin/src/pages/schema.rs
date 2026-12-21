//! The schema page (`routers/extras.py`, `schema.py`): what a sample of a
//! collection's documents holds, path by path.
//!
//! The page runs one command as whoever is logged in, a `$sample` of the
//! size chosen, and walks what comes back. For each path it says in how
//! many of the sampled documents the path occurs, and which BSON types the
//! values there have, by the names `$type` gives them (`int`, `long`,
//! `double` and `decimal` are four types, never one "number").
//!
//! **Bounds.** A collection may hold documents of any shape, and a shape
//! chosen to be expensive. The work is bounded on every side:
//!
//! * the sample is one of [`SAMPLE_SIZES`], and the server is given
//!   [`client::SAMPLE_MAX_TIME_MS`] to produce it;
//! * it is read a batch at a time and walked as it arrives, so the console
//!   never holds more than a batch;
//! * at most [`MAX_VALUES`] values are walked, [`MAX_PATHS`] distinct paths
//!   listed, [`MAX_DEPTH`] levels entered, and a path longer than
//!   [`MAX_PATH_BYTES`] bytes is counted and not listed.
//!
//! When a bound is met the page says which, and what was left out.
//!
//! A path is kept as its segments, not as one dotted string: a field's
//! name may itself hold a dot, and the element of an array is not a field
//! named `[]`. The template shows each segment on its own.

use std::collections::BTreeMap;

use super::*;

/// The sample sizes the page offers. The first is the default.
pub(super) const SAMPLE_SIZES: [i64; 3] = [100, 500, 1000];

/// The most values (fields and array elements, at any depth) the page
/// walks. Past it the rest of the sample is not fetched.
const MAX_VALUES: usize = 250_000;

/// The most distinct paths the page lists.
const MAX_PATHS: usize = 500;

/// The most levels below a document's top the page enters.
const MAX_DEPTH: usize = 16;

/// The longest path the page lists, in bytes of its field names.
const MAX_PATH_BYTES: usize = 512;

/// The size the address asks for, if it is one the page offers.
pub(super) fn chosen_size(raw: Option<&str>, offered: &[i64], default: i64) -> i64 {
    raw.and_then(|raw| raw.trim().parse::<i64>().ok())
        .filter(|size| offered.contains(size))
        .unwrap_or(default)
}

/// A value's BSON type, by the name `$type` gives it.
pub(super) fn type_name(value: &Bson) -> &'static str {
    match value {
        Bson::Double(_) => "double",
        Bson::String(_) => "string",
        Bson::Document(_) => "object",
        Bson::Array(_) => "array",
        Bson::Binary(_) => "binData",
        Bson::Undefined => "undefined",
        Bson::ObjectId(_) => "objectId",
        Bson::Boolean(_) => "bool",
        Bson::DateTime(_) => "date",
        Bson::Null => "null",
        Bson::RegularExpression(_) => "regex",
        Bson::DbPointer(_) => "dbPointer",
        Bson::JavaScriptCode(_) => "javascript",
        Bson::Symbol(_) => "symbol",
        Bson::JavaScriptCodeWithScope(_) => "javascriptWithScope",
        Bson::Int32(_) => "int",
        Bson::Timestamp(_) => "timestamp",
        Bson::Int64(_) => "long",
        Bson::Decimal128(_) => "decimal",
        Bson::MinKey => "minKey",
        Bson::MaxKey => "maxKey",
    }
}

/// One step of a path.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Step {
    /// A field, by its name as stored (which may hold a dot, be empty, or
    /// be markup).
    Field(String),
    /// Any element of an array.
    Element,
}

/// What was seen at one path.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct Seen {
    /// The sampled documents the path occurs in.
    docs: usize,
    /// The number (from 1) of the last document it was seen in.
    last_doc: usize,
    /// The values seen there, by type. (More than `docs` when the path
    /// goes through an array.)
    types: BTreeMap<&'static str, usize>,
}

/// What a sample holds, as far as it was walked.
#[derive(Debug, Default)]
struct Survey {
    paths: BTreeMap<Vec<Step>, Seen>,
    /// Documents walked, the one a bound stopped in included.
    docs: usize,
    /// Values walked.
    values: usize,
    /// Values at a path that was not listed because [`MAX_PATHS`] were.
    unlisted: usize,
    /// Values at a path longer than [`MAX_PATH_BYTES`].
    too_long: usize,
    /// Documents and arrays at [`MAX_DEPTH`] that were not entered.
    too_deep: usize,
    /// Whether [`MAX_VALUES`] was met: the walk stopped there.
    exhausted: bool,
}

impl Survey {
    /// Walk one document. Whether another is wanted.
    fn document(&mut self, doc: &Document) -> bool {
        self.docs += 1;
        let mut path = Vec::new();
        for (name, value) in doc {
            path.push(Step::Field(name.clone()));
            self.value(&mut path, name.len(), value);
            path.pop();
        }
        !self.exhausted
    }

    /// Walk `value`, which is at `path`; `bytes` is the length of the
    /// path's field names.
    fn value(&mut self, path: &mut Vec<Step>, bytes: usize, value: &Bson) {
        if self.exhausted {
            return;
        }
        if self.values >= MAX_VALUES {
            self.exhausted = true;
            return;
        }
        self.values += 1;
        if bytes > MAX_PATH_BYTES {
            self.too_long += 1;
            return;
        }
        if !self.paths.contains_key(path.as_slice()) {
            if self.paths.len() >= MAX_PATHS {
                self.unlisted += 1;
                return;
            }
            self.paths.insert(path.clone(), Seen::default());
        }
        let doc = self.docs;
        let seen = self
            .paths
            .get_mut(path.as_slice())
            .expect("the path was just looked up or put there");
        if seen.last_doc != doc {
            seen.last_doc = doc;
            seen.docs += 1;
        }
        *seen.types.entry(type_name(value)).or_default() += 1;
        match value {
            Bson::Document(inner) if !inner.is_empty() => {
                if path.len() >= MAX_DEPTH {
                    self.too_deep += 1;
                    return;
                }
                for (name, value) in inner {
                    path.push(Step::Field(name.clone()));
                    self.value(path, bytes + name.len(), value);
                    path.pop();
                }
            }
            Bson::Array(items) if !items.is_empty() => {
                if path.len() >= MAX_DEPTH {
                    self.too_deep += 1;
                    return;
                }
                path.push(Step::Element);
                for item in items {
                    self.value(path, bytes, item);
                }
                path.pop();
            }
            _ => {}
        }
    }

    /// The table's rows, in path order.
    fn rows(&self) -> Vec<Value> {
        self.paths
            .iter()
            .map(|(path, seen)| {
                let steps: Vec<Value> = path
                    .iter()
                    .map(|step| match step {
                        Step::Field(name) => json!({"name": name, "element": false}),
                        Step::Element => json!({"name": "", "element": true}),
                    })
                    .collect();
                // The most frequent type first; ties by name.
                let mut types: Vec<(&str, usize)> =
                    seen.types.iter().map(|(name, n)| (*name, *n)).collect();
                types.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
                json!({
                    "steps": steps,
                    "docs": seen.docs,
                    "presence": percent(seen.docs, self.docs),
                    "types": types
                        .iter()
                        .map(|(name, n)| json!({"name": name, "count": n}))
                        .collect::<Vec<_>>(),
                })
            })
            .collect()
    }

    /// What the page says about the bounds that were met.
    fn limits(&self, read_to_the_end: bool) -> Vec<String> {
        let mut limits = Vec::new();
        if self.exhausted || !read_to_the_end {
            limits.push(format!(
                "The page walks at most {} values of a sample. That many were reached in \
                 document {}: the rest of that document and of the sample was not read, and the \
                 figures below are of the part that was.",
                format::format_count(MAX_VALUES as i64),
                format::format_count(self.docs as i64),
            ));
        }
        if self.unlisted > 0 {
            limits.push(format!(
                "The page lists at most {MAX_PATHS} distinct paths. {} at other paths were \
                 seen and are not listed.",
                counted(self.unlisted, "value", "values"),
            ));
        }
        if self.too_long > 0 {
            limits.push(format!(
                "{} at a path whose field names are longer than {MAX_PATH_BYTES} bytes together \
                 {} seen and not listed.",
                counted(self.too_long, "value", "values"),
                if self.too_long == 1 { "was" } else { "were" },
            ));
        }
        if self.too_deep > 0 {
            limits.push(format!(
                "{} more than {MAX_DEPTH} levels down {} counted and not entered.",
                counted(self.too_deep, "document or array", "documents and arrays"),
                if self.too_deep == 1 { "was" } else { "were" },
            ));
        }
        limits
    }
}

fn counted(n: usize, one: &str, many: &str) -> String {
    format!(
        "{} {}",
        format::format_count(n as i64),
        if n == 1 { one } else { many }
    )
}

/// `part` of `whole` as a whole percentage. Never 0% for a path that was
/// seen, nor 100% for one that some document lacks.
fn percent(part: usize, whole: usize) -> String {
    if whole == 0 {
        return "0%".to_string();
    }
    let exact = part as f64 * 100.0 / whole as f64;
    let shown = if part == whole {
        100.0
    } else if part == 0 {
        0.0
    } else {
        exact.round().clamp(1.0, 99.0)
    };
    format!("{shown:.0}%")
}

impl Pages {
    /// `GET /db/{db}/{coll}/schema?size=`.
    pub(super) fn schema_page(
        &self,
        visit: &Visit,
        request: &Request,
        db: &str,
        coll: &str,
    ) -> Result<Response, PageError> {
        let size = chosen_size(request.query("size"), &SAMPLE_SIZES, SAMPLE_SIZES[0]);
        let mut survey = Survey::default();
        let mut status = 200;
        let mut errors = Vec::new();
        // A sample can take the server a while. On a connection of its own
        // (the same user's), so that the other pages do not wait behind it.
        let conn = visit.conn.another();
        let sampled = client::sample_each(&*conn, db, coll, size, None, &mut |doc| {
            survey.document(doc)
        });
        let read_to_the_end = match sampled {
            Ok(read_to_the_end) => read_to_the_end,
            Err(e) => {
                let (refused, message) = refusal(e)?;
                log::warn!("admin console: a sample of {db:?}.{coll:?} was refused: {message:?}");
                status = refused;
                errors.push(message);
                // What was walked before the server stopped is not shown
                // as if it were the sample.
                survey = Survey::default();
                true
            }
        };
        self.page(
            visit,
            status,
            "pages/schema.html",
            &format!("Schema of {db}.{coll}"),
            "databases",
            json!({
                "db_name": db,
                "coll_name": coll,
                "size": size,
                "sizes": SAMPLE_SIZES,
                "errors": errors,
                "sampled": survey.docs,
                "values": format::format_count(survey.values as i64),
                "rows": survey.rows(),
                "limits": survey.limits(read_to_the_end),
                "max_seconds": client::SAMPLE_MAX_TIME_MS / 1000,
            }),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bson::doc;

    fn field(name: &str) -> Step {
        Step::Field(name.to_string())
    }

    fn types(seen: &Seen) -> Vec<(&'static str, usize)> {
        seen.types.iter().map(|(name, n)| (*name, *n)).collect()
    }

    #[test]
    fn every_bson_type_has_the_name_type_gives_it() {
        let oid = bson::oid::ObjectId::new();
        let values = [
            (Bson::Double(1.0), "double"),
            (Bson::String("1".into()), "string"),
            (Bson::Document(doc! {}), "object"),
            (Bson::Array(vec![]), "array"),
            (
                Bson::Binary(bson::Binary {
                    subtype: bson::spec::BinarySubtype::Generic,
                    bytes: vec![1],
                }),
                "binData",
            ),
            (Bson::Undefined, "undefined"),
            (Bson::ObjectId(oid), "objectId"),
            (Bson::Boolean(true), "bool"),
            (Bson::DateTime(bson::DateTime::from_millis(1)), "date"),
            (Bson::Null, "null"),
            (
                Bson::RegularExpression(bson::Regex {
                    pattern: "a".into(),
                    options: "i".into(),
                }),
                "regex",
            ),
            (Bson::JavaScriptCode("1".into()), "javascript"),
            (Bson::Symbol("s".into()), "symbol"),
            (
                Bson::JavaScriptCodeWithScope(bson::JavaScriptCodeWithScope {
                    code: "1".into(),
                    scope: doc! {},
                }),
                "javascriptWithScope",
            ),
            (Bson::Int32(1), "int"),
            (
                Bson::Timestamp(bson::Timestamp {
                    time: 1,
                    increment: 1,
                }),
                "timestamp",
            ),
            (Bson::Int64(1), "long"),
            (Bson::Decimal128("1".parse().unwrap()), "decimal"),
            (Bson::MinKey, "minKey"),
            (Bson::MaxKey, "maxKey"),
        ];
        let names: Vec<&str> = values.iter().map(|(value, _)| type_name(value)).collect();
        let wanted: Vec<&str> = values.iter().map(|(_, name)| *name).collect();
        assert_eq!(names, wanted);
        // Twenty types, twenty names. (The twenty-first, `dbPointer`, is
        // one the `bson` crate gives no way to make outside a decode.)
        let mut distinct = names.clone();
        distinct.sort_unstable();
        distinct.dedup();
        assert_eq!(distinct.len(), 20);
    }

    #[test]
    fn the_four_numbers_are_four_types_and_presence_counts_documents() {
        let mut survey = Survey::default();
        for doc in [
            doc! {"n": 1_i32, "s": "a"},
            doc! {"n": 1_i64},
            doc! {"n": 1.0, "s": Bson::Null},
            doc! {"n": Bson::Decimal128("1".parse().unwrap())},
            doc! {"n": 2_i32},
        ] {
            assert!(survey.document(&doc));
        }
        let n = &survey.paths[&vec![field("n")]];
        assert_eq!(n.docs, 5);
        assert_eq!(
            types(n),
            [("decimal", 1), ("double", 1), ("int", 2), ("long", 1)]
        );
        let s = &survey.paths[&vec![field("s")]];
        assert_eq!((s.docs, types(s)), (2, vec![("null", 1), ("string", 1)]));
        let rows = survey.rows();
        assert_eq!(rows[0]["presence"], "100%");
        assert_eq!(rows[1]["presence"], "40%");
        // The most frequent type first, then by name.
        let shown: Vec<&str> = rows[0]["types"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert_eq!(shown, ["int", "decimal", "double", "long"]);
        assert!(survey.limits(true).is_empty());
    }

    #[test]
    fn nested_documents_and_arrays_are_walked_and_a_dot_in_a_name_is_not_a_level() {
        let mut survey = Survey::default();
        survey.document(&doc! {
            "a": {"b": 1_i32, "": true},
            "a.b": "one field",
            "list": [1_i32, "two", {"k": 1_i64}, [3.0, {"k": "deep"}]],
            "$where": 1_i32,
        });
        survey.document(&doc! {"list": [{"k": 2_i64}, {"k": 3_i64}], "empty": [], "none": {}});
        let paths: Vec<&Vec<Step>> = survey.paths.keys().collect();
        assert_eq!(
            paths,
            [
                &vec![field("$where")],
                &vec![field("a")],
                &vec![field("a"), field("")],
                &vec![field("a"), field("b")],
                &vec![field("a.b")],
                &vec![field("empty")],
                &vec![field("list")],
                &vec![field("list"), Step::Element],
                &vec![field("list"), Step::Element, field("k")],
                &vec![field("list"), Step::Element, Step::Element],
                &vec![field("list"), Step::Element, Step::Element, field("k")],
                &vec![field("none")],
            ]
        );
        // The elements of an array are values of one path: three in two
        // documents here, and the path is in two documents.
        let k = &survey.paths[&vec![field("list"), Step::Element, field("k")]];
        assert_eq!((k.docs, types(k)), (2, vec![("long", 3)]));
        let elements = &survey.paths[&vec![field("list"), Step::Element]];
        assert_eq!(
            types(elements),
            [("array", 1), ("int", 1), ("object", 3), ("string", 1)]
        );
        // A field named `a.b` and the field `b` of `a` are two paths.
        assert_eq!(types(&survey.paths[&vec![field("a.b")]]), [("string", 1)]);
        assert_eq!(
            types(&survey.paths[&vec![field("a"), field("b")]]),
            [("int", 1)]
        );
        let rows = survey.rows();
        assert_eq!(
            rows[8]["steps"],
            json!([
                {"name": "list", "element": false},
                {"name": "", "element": true},
                {"name": "k", "element": false},
            ])
        );
    }

    #[test]
    fn the_walk_stops_at_its_number_of_values_and_says_where() {
        let wide: Document = (0..10).map(|i| (format!("f{i}"), Bson::Int32(i))).collect();
        let row = Bson::Array(vec![Bson::Int32(1); 999]);
        let big = doc! {"rows": vec![row; 300]};
        let mut survey = Survey::default();
        assert!(survey.document(&wide));
        // 1 + 300 * (1 + 999) values: more than the walk takes.
        assert!(!survey.document(&big));
        assert!(survey.exhausted);
        assert_eq!(survey.values, MAX_VALUES);
        assert_eq!(survey.docs, 2);
        // Nothing more is walked, whatever is offered.
        assert!(!survey.document(&wide));
        assert_eq!(survey.values, MAX_VALUES);
        let limits = survey.limits(false);
        assert_eq!(limits.len(), 1);
        assert!(
            limits[0].starts_with("The page walks at most 250,000 values of a sample."),
            "{limits:?}"
        );
    }

    #[test]
    fn distinct_paths_long_paths_and_depth_are_each_capped_and_counted() {
        // More distinct paths than are listed.
        let many: Document = (0..MAX_PATHS + 25)
            .map(|i| (format!("field-{i:04}"), Bson::Int32(1)))
            .collect();
        let mut survey = Survey::default();
        survey.document(&many);
        survey.document(&many);
        assert_eq!(survey.paths.len(), MAX_PATHS);
        assert_eq!(survey.unlisted, 50);
        // A path that was listed goes on being counted.
        assert_eq!(survey.paths[&vec![field("field-0000")]].docs, 2);
        assert!(survey.limits(true)[0].contains("50 values at other paths"));

        // A name longer than a path may be, and what is under it.
        let long = "n".repeat(MAX_PATH_BYTES + 1);
        let mut survey = Survey::default();
        let mut named_long = Document::new();
        named_long.insert(long.clone(), doc! {"under": 1_i32});
        let mut under_short = Document::new();
        under_short.insert(long, 1_i32);
        named_long.insert("short", under_short);
        survey.document(&named_long);
        assert_eq!(
            survey.paths.keys().collect::<Vec<_>>(),
            [&vec![field("short")]]
        );
        assert_eq!((survey.too_long, survey.values), (2, 3));
        assert!(survey.limits(true)[0].starts_with("2 values at a path whose field names"));

        // Deeper than the walk goes: arrays in arrays, documents in documents.
        let mut nested = Bson::Int32(1);
        for level in 0..40 {
            nested = if level % 2 == 0 {
                Bson::Array(vec![nested])
            } else {
                Bson::Document(doc! {"d": nested})
            };
        }
        let mut survey = Survey::default();
        survey.document(&doc! {"top": nested});
        assert_eq!(survey.too_deep, 1);
        assert_eq!(survey.paths.len(), MAX_DEPTH);
        assert!(survey.paths.keys().all(|path| path.len() <= MAX_DEPTH));
        assert_eq!(
            survey.limits(true),
            ["1 document or array more than 16 levels down was counted and not entered."]
        );
    }

    #[test]
    fn a_size_is_one_the_page_offers_or_the_default() {
        for (raw, size) in [
            (None, 100),
            (Some("500"), 500),
            (Some(" 1000 "), 1000),
            (Some("1001"), 100),
            (Some("99999999999999999999"), 100),
            (Some("-1"), 100),
            (Some("0"), 100),
            (Some("500; drop"), 100),
            (Some(""), 100),
        ] {
            assert_eq!(chosen_size(raw, &SAMPLE_SIZES, 100), size, "{raw:?}");
        }
    }

    #[test]
    fn a_percentage_is_never_rounded_to_all_or_none() {
        assert_eq!(percent(0, 0), "0%");
        assert_eq!(percent(1000, 1000), "100%");
        assert_eq!(percent(999, 1000), "99%");
        assert_eq!(percent(1, 1000), "1%");
        assert_eq!(percent(1, 3), "33%");
        assert_eq!(percent(0, 10), "0%");
    }
}
