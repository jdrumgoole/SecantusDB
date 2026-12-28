//! A text index's specification, and the keys it gives a document.

use std::collections::BTreeMap;

use bson::{Bson, Document};

use super::language::Language;
use super::tokenizer::{terms, Sensitivity};

/// The wildcard weight's name: every string of a document is indexed.
pub const WILDCARD: &str = "$**";
/// The key pattern's two text fields, where the catalog keeps the spec.
pub const TERM_FIELD: &str = "_fts";
pub const SCORE_FIELD: &str = "_ftsx";

/// A text index as its catalog entry describes it.
#[derive(Clone, Debug, PartialEq)]
pub struct TextSpec {
    /// The weight of each field, but for the wildcard's.
    weights: BTreeMap<String, f64>,
    /// The index has `$**`: a field with no weight of its own weighs 1,
    /// whatever weight `$**` is given.
    wildcard: bool,
    default_language: Language,
    /// The field of a document (or of a sub-document) that names its
    /// language.
    language_override: String,
    version: i32,
    /// The ascending / descending fields before the text ones, and after.
    prefix: Vec<String>,
    suffix: Vec<String>,
}

/// Why a document has no place in a text index: mongod's code and message.
pub type KeyProblem = (i32, String);

fn number(v: &Bson) -> Option<f64> {
    match v {
        Bson::Int32(n) => Some(f64::from(*n)),
        Bson::Int64(n) => Some(*n as f64),
        Bson::Double(n) => Some(*n),
        _ => None,
    }
}

/// Whether an index key pattern is a text index's.
pub fn is_text_key(key: &Document) -> bool {
    key.values().any(|v| v.as_str() == Some("text"))
}

/// One string of a document the index reads: its text, its language and the
/// weight of its field.
struct Leaf<'a> {
    text: &'a str,
    language: Language,
    weight: f64,
}

impl TextSpec {
    /// The index of catalog key `key` (`{_fts: "text", _ftsx: 1}`, with its
    /// other fields) and `options`. `None` when it is not a text index's.
    pub fn parse(key: &Document, options: &Document) -> Option<TextSpec> {
        let at = key.keys().position(|k| k == TERM_FIELD)?;
        key.get_str(TERM_FIELD).ok().filter(|v| *v == "text")?;
        let mut weights = BTreeMap::new();
        let mut wildcard = false;
        for (field, weight) in options.get_document("weights").ok()? {
            let weight = number(weight)?;
            if field == WILDCARD {
                wildcard = true;
            } else {
                weights.insert(field.clone(), weight);
            }
        }
        let fields: Vec<String> = key.keys().cloned().collect();
        Some(TextSpec {
            weights,
            wildcard,
            default_language: options
                .get_str("default_language")
                .ok()
                .and_then(Language::parse)
                .unwrap_or(Language::English),
            language_override: options
                .get_str("language_override")
                .unwrap_or("language")
                .to_string(),
            version: options
                .get("textIndexVersion")
                .and_then(number)
                .map_or(3, |v| v as i32),
            prefix: fields[..at].to_vec(),
            suffix: fields.get(at + 2..).unwrap_or_default().to_vec(),
        })
    }

    pub fn default_language(&self) -> Language {
        self.default_language
    }

    pub fn version(&self) -> i32 {
        self.version
    }

    pub fn prefix(&self) -> &[String] {
        &self.prefix
    }

    pub fn suffix(&self) -> &[String] {
        &self.suffix
    }

    /// The language of `doc` by its override field, `outer` when it has none.
    fn language_of(&self, doc: &Document, outer: Language) -> Result<Language, KeyProblem> {
        match doc.get(&self.language_override) {
            None => Ok(outer),
            Some(Bson::String(name)) => Language::parse(name)
                .ok_or_else(|| (17262, format!("language override unsupported: {name}"))),
            Some(_) => Err((
                17261,
                "found language override field in document with non-string type".into(),
            )),
        }
    }

    /// The weight of the field at `path`, if the index reads it.
    fn weight(&self, path: &str) -> Option<f64> {
        self.weights
            .get(path)
            .copied()
            .or(self.wildcard.then_some(1.0))
    }

    /// Whether the index reads a field below `path`.
    fn reads_below(&self, path: &str) -> bool {
        self.wildcard
            || self
                .weights
                .range(path.to_string()..)
                .take_while(|(field, _)| field.starts_with(path))
                .any(|(field, _)| field[path.len()..].starts_with('.'))
    }

    fn walk<'a>(
        &self,
        doc: &'a Document,
        path: &str,
        outer: Language,
        out: &mut Vec<Leaf<'a>>,
    ) -> Result<(), KeyProblem> {
        let language = self.language_of(doc, outer)?;
        for (field, value) in doc {
            // A field with a dot in its name is no path's. A wildcard index
            // reads neither the language nor a field whose name starts with
            // `$`.
            if field.contains('.')
                || (self.wildcard && (field == &self.language_override || field.starts_with('$')))
            {
                continue;
            }
            let path = if path.is_empty() {
                field.clone()
            } else {
                format!("{path}.{field}")
            };
            self.value(value, &path, language, false, out)?;
        }
        Ok(())
    }

    fn value<'a>(
        &self,
        value: &'a Bson,
        path: &str,
        language: Language,
        in_array: bool,
        out: &mut Vec<Leaf<'a>>,
    ) -> Result<(), KeyProblem> {
        match value {
            Bson::String(text) => {
                // mongod reads a string up to its first NUL.
                let text = text.split('\0').next().unwrap_or_default();
                if let Some(weight) = self.weight(path) {
                    out.push(Leaf {
                        text,
                        language,
                        weight,
                    });
                }
            }
            Bson::Document(doc) if self.reads_below(path) => {
                self.walk(doc, path, language, out)?;
            }
            // An array inside an array is read by a wildcard index alone.
            Bson::Array(items) if !in_array || self.wildcard => {
                for item in items {
                    self.value(item, path, language, true, out)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// Every string of `doc` the index reads, with its language.
    pub(super) fn strings<'a>(
        &self,
        doc: &'a Document,
    ) -> Result<Vec<(&'a str, Language)>, KeyProblem> {
        let mut leaves = Vec::new();
        self.walk(doc, "", self.default_language, &mut leaves)?;
        Ok(leaves.into_iter().map(|l| (l.text, l.language)).collect())
    }

    /// Why the index cannot hold `doc`, if it cannot.
    pub fn problem(&self, doc: &Document) -> Option<KeyProblem> {
        plain_fields(doc, &self.prefix)
            .and_then(|_| plain_fields(doc, &self.suffix))
            .and_then(|_| self.walk(doc, "", self.default_language, &mut Vec::new()))
            .err()
    }

    /// The score of every term of `doc`.
    pub fn scores(&self, doc: &Document) -> Result<BTreeMap<String, f64>, KeyProblem> {
        let mut leaves = Vec::new();
        self.walk(doc, "", self.default_language, &mut leaves)?;
        let mut scores = BTreeMap::new();
        for leaf in &leaves {
            add_scores(leaf, &mut scores);
        }
        Ok(scores)
    }

    /// The keys `doc` has in the index: a value per key field.
    pub fn keys(&self, doc: &Document) -> Result<Vec<Vec<Bson>>, KeyProblem> {
        let prefix = plain_fields(doc, &self.prefix)?;
        let suffix = plain_fields(doc, &self.suffix)?;
        Ok(self
            .scores(doc)?
            .into_iter()
            .map(|(term, score)| {
                let mut key = prefix.clone();
                key.push(super::index_key::key_term(&term));
                key.push(Bson::Double(score));
                key.extend(suffix.iter().cloned());
                key
            })
            .collect())
    }
}

/// The values of the fields before or after the text ones, null for a
/// missing one. An array on the way to one is refused.
fn plain_fields(doc: &Document, fields: &[String]) -> Result<Vec<Bson>, KeyProblem> {
    fields
        .iter()
        .map(|field| {
            if crate::hashed::array_along_path(doc, field).is_some() {
                return Err((
                    201,
                    format!(
                        "Field '{field}' of text index contains an array in document: {}",
                        crate::query::bson_value_repr(&Bson::Document(doc.clone()))
                    ),
                ));
            }
            Ok(crate::paths::get_path(doc, field)
                .cloned()
                .unwrap_or(Bson::Null))
        })
        .collect()
}

/// How often a term stands in one string, and what each time adds.
#[derive(Default)]
struct Found {
    count: f64,
    /// 1 for the first, half as much for each one after.
    frequency: f64,
    next: f64,
}

/// Add one string's score for each of its terms: what its repetitions add
/// up to, by its share of the string's terms, a tenth more when the string
/// is the term and nothing else, times the field's weight.
fn add_scores(leaf: &Leaf<'_>, scores: &mut BTreeMap<String, f64>) {
    let mut found: BTreeMap<String, Found> = BTreeMap::new();
    let mut total = 0u32;
    for term in terms(leaf.text, leaf.language, Sensitivity::default()) {
        let f = found.entry(term).or_default();
        f.next = if f.count == 0.0 { 1.0 } else { f.next * 2.0 };
        f.count += 1.0;
        f.frequency += 1.0 / f.next;
        total += 1;
    }
    for (term, f) in found {
        let share = 0.5 * f.count / f64::from(total) + 0.5;
        let whole = if leaf.text.eq_ignore_ascii_case(&term) {
            1.0 + 0.1
        } else {
            1.0
        };
        *scores.entry(term).or_insert(0.0) += leaf.weight * f.frequency * share * whole;
    }
}
