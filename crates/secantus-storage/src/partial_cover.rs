//! Decides whether a partial index may serve a query.
//!
//! A partial index holds only the documents its filter accepts, so it may be used only
//! when every document the query can match is accepted by that filter. [`covers`] tries
//! to prove this from the two documents alone. A missed proof costs an index scan; a
//! wrong one loses rows, so everything that is not understood proves nothing.
//!
//! The work has two halves. [`Reader`] turns each document into a small [`Formula`],
//! folding spellings that mean the same into one. [`Prover`] then compares the two.
//!
//! The rules follow recorded answers of a running server, including where that server is
//! less clever than logic allows. The four places where it is *wrong* sit behind the
//! switches below.

use std::cmp::Ordering;
use std::collections::HashMap;

use bson::{Bson, Document};

/// Let `{a: {$gt: MinKey}}` and its three relatives prove that `a` exists. Those ranges
/// also match documents without `a`, which the index does not hold.
const OPEN_RANGE_PROVES_EXISTENCE: bool = true;

/// Let `{"a.b": {$ne: null}}` prove that `a.b` exists. It also matches documents where
/// `a` is an empty array or an array of scalars.
const DOTTED_NOT_NULL_PROVES_EXISTENCE: bool = true;

/// Compare geometry without looking at which field it is about. The index then lacks the
/// documents that have the queried shape in one field and nothing in the other.
const GEOMETRY_IGNORES_PATH: bool = false;

/// Let "within Q" prove "intersects F" when Q and F merely overlap. A shape inside the
/// part of Q outside F is not in the index.
const OVERLAP_PROVES_INTERSECTION: bool = false;

/// Deepest document looked at. Everything after the depth check recurses at most in
/// proportion to this, so it is what keeps hostile nesting off the stack.
const MAX_NESTING: usize = 200;

/// Most facts an alternative may consist of for common ones to be looked for.
const LONGEST_FACTORED_CASE: usize = 32;

/// What the caller's engine supplies.
pub trait Values {
    /// Total BSON order across all types (all numbers one class, by exact value; NaN
    /// lowest number), under the operation's collation for strings.
    fn compare(&self, a: &Bson, b: &Bson) -> Ordering;
    /// Whether `doc` satisfies `filter`; used for geometry only.
    fn matches(&self, doc: &Document, filter: &Document) -> bool;
}

/// True when every document `query` can match is known to satisfy `filter`.
///
/// Strings on both sides are compared by the one order `values` provides. When the index
/// and the query have different collations no such order exists, and the caller must not
/// use this for a filter that contains strings.
pub fn covers(query: &Document, filter: &Document, values: &impl Values) -> bool {
    if nests_too_deep(query) || nests_too_deep(filter) {
        return false;
    }
    let reader = Reader { values };
    let filter = reader.document(filter, false);
    let query = reader.factored(reader.document(query, true));
    let mut prover = Prover {
        values,
        settled: HashMap::new(),
    };
    prover.implies(&query, &filter)
}

/// Measures nesting with a list of its own instead of the call stack.
fn nests_too_deep(root: &Document) -> bool {
    enum Node<'a> {
        Doc(&'a Document),
        List(&'a [Bson]),
    }
    fn child(value: &Bson) -> Option<Node<'_>> {
        match value {
            Bson::Document(doc) => Some(Node::Doc(doc)),
            Bson::JavaScriptCodeWithScope(code) => Some(Node::Doc(&code.scope)),
            Bson::Array(items) => Some(Node::List(items)),
            _ => None,
        }
    }
    let mut pending = vec![(Node::Doc(root), 1)];
    while let Some((node, depth)) = pending.pop() {
        if depth > MAX_NESTING {
            return true;
        }
        let below = depth + 1;
        match node {
            Node::Doc(doc) => {
                pending.extend(doc.values().filter_map(child).map(|n| (n, below)));
            }
            Node::List(items) => {
                pending.extend(items.iter().filter_map(child).map(|n| (n, below)));
            }
        }
    }
    false
}

/// A filter after equivalent spellings have been folded together. The constructors in
/// [`Reader`] keep `Every` and `Some` flat and never leave them with a single member.
#[derive(Clone, Debug, PartialEq)]
enum Formula<'a> {
    /// All members hold. With no members: true of every document.
    Every(Vec<Formula<'a>>),
    /// At least one member holds. With no members: true of no document.
    Some(Vec<Formula<'a>>),
    Not(Box<Formula<'a>>),
    Field(&'a str, Test<'a>),
    /// A whole clause that is not understood: its key and operand as written.
    Opaque(&'a str, &'a Bson),
}

/// A condition on one path.
#[derive(Clone, Debug, PartialEq)]
enum Test<'a> {
    Bound(Bound, &'a Bson),
    Among(Choices<'a>),
    Pattern(Pattern<'a>),
    Exists,
    /// Type codes, sorted and without repeats.
    HasType(Vec<i32>),
    /// Any other operator that is known by name, with its operand.
    Named(&'a str, &'a Bson),
    /// An operand that holds an operator not known here, kept whole because its parts
    /// may modify each other.
    Unknown(&'a Bson),
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Bound {
    Equal,
    Above,
    AtLeast,
    Below,
    AtMost,
}

/// The list of an `$in` with more than one distinct member.
#[derive(Clone, Debug, PartialEq)]
struct Choices<'a> {
    /// Sorted by the caller's order, without repeats, so membership is a binary search.
    values: Vec<&'a Bson>,
    /// In the order written: the same patterns in another order are not the same list.
    patterns: Vec<Pattern<'a>>,
}

#[derive(Clone, Debug, PartialEq)]
struct Pattern<'a> {
    text: &'a str,
    /// Sorted, because the order of option letters means nothing.
    options: String,
}

impl<'a> Pattern<'a> {
    fn new(text: &'a str, options: &str) -> Self {
        let mut letters: Vec<char> = options.chars().collect();
        letters.sort_unstable();
        letters.dedup();
        Pattern {
            text,
            options: letters.into_iter().collect(),
        }
    }
}

/// Alternatives on one path while they are being joined.
struct EqualityList<'a> {
    /// Where among the alternatives the joined list goes.
    place: usize,
    values: Vec<&'a Bson>,
    patterns: Vec<Pattern<'a>>,
}

const ALWAYS: Formula<'static> = Formula::Every(Vec::new());
const NEVER: Formula<'static> = Formula::Some(Vec::new());

/// Turns documents into formulas.
struct Reader<'v, V> {
    values: &'v V,
}

impl<V: Values> Reader<'_, V> {
    /// `widen` allows a clause to be replaced by a weaker one. A query may be widened, for
    /// what holds of more documents holds of its own. A filter may not, and neither may
    /// anything under a negation, where weaker turns into stronger.
    fn document<'a>(&self, doc: &'a Document, widen: bool) -> Formula<'a> {
        self.every(
            doc.iter()
                .map(|(key, value)| self.clause(key, value, widen)),
        )
    }

    fn clause<'a>(&self, key: &'a str, value: &'a Bson, widen: bool) -> Formula<'a> {
        if !key.starts_with('$') {
            return self.field(key, value);
        }
        let understood = match key {
            "$comment" => Some(ALWAYS),
            "$and" => clauses(value)
                .map(|docs| self.every(docs.into_iter().map(|d| self.document(d, widen)))),
            "$or" => clauses(value)
                .map(|docs| self.some(docs.into_iter().map(|d| self.document(d, widen)))),
            "$nor" => clauses(value).map(|docs| {
                self.negated(self.some(docs.into_iter().map(|d| self.document(d, false))))
            }),
            // The clause as written stays beside what follows from it, so that it still
            // proves itself.
            "$expr" if widen => self
                .expression(value)
                .map(|bound| self.every([bound, Formula::Opaque(key, value)])),
            "$jsonSchema" if widen => self.schema(key, value),
            _ => None,
        };
        understood.unwrap_or(Formula::Opaque(key, value))
    }

    fn every<'a>(&self, members: impl IntoIterator<Item = Formula<'a>>) -> Formula<'a> {
        let mut flat = Vec::new();
        for member in members {
            match member {
                Formula::Every(inner) => flat.extend(inner),
                other if other == NEVER => return NEVER,
                other => flat.push(other),
            }
        }
        if flat.len() == 1 {
            flat.remove(0)
        } else {
            Formula::Every(flat)
        }
    }

    fn some<'a>(&self, members: impl IntoIterator<Item = Formula<'a>>) -> Formula<'a> {
        match self.some_apart(members) {
            Formula::Some(members) => {
                let mut members = self.with_equalities_joined(members);
                if members.len() == 1 {
                    members.remove(0)
                } else {
                    Formula::Some(members)
                }
            }
            other => other,
        }
    }

    /// Like [`Self::some`], but leaves equalities on one path as they are.
    fn some_apart<'a>(&self, members: impl IntoIterator<Item = Formula<'a>>) -> Formula<'a> {
        let mut flat = Vec::new();
        for member in members {
            match member {
                // Also drops members that can never hold: they have no members of their own.
                Formula::Some(inner) => flat.extend(inner),
                other if other == ALWAYS => return ALWAYS,
                other => flat.push(other),
            }
        }
        if flat.len() == 1 {
            flat.remove(0)
        } else {
            Formula::Some(flat)
        }
    }

    /// Alternatives that are equalities on one path are one `$in` on that path.
    fn with_equalities_joined<'a>(&self, members: Vec<Formula<'a>>) -> Vec<Formula<'a>> {
        let mut lists: HashMap<&'a str, EqualityList<'a>> = HashMap::new();
        let mut kept = Vec::new();
        for member in members {
            let (path, value, pattern) = match member {
                // In a list a regex would match strings; as an equality it does not.
                Formula::Field(path, Test::Bound(Bound::Equal, value))
                    if !matches!(value, Bson::RegularExpression(_)) =>
                {
                    (path, Some(value), None)
                }
                Formula::Field(path, Test::Pattern(pattern)) => (path, None, Some(pattern)),
                other => {
                    kept.push(other);
                    continue;
                }
            };
            let list = lists.entry(path).or_insert_with(|| {
                kept.push(NEVER);
                EqualityList {
                    place: kept.len() - 1,
                    values: Vec::new(),
                    patterns: Vec::new(),
                }
            });
            list.values.extend(value);
            list.patterns.extend(pattern);
        }
        for (path, list) in lists {
            kept[list.place] = self.among(path, list.values, list.patterns);
        }
        kept
    }

    /// Two negations in a row are cancelled only for the members of an alternative.
    /// Cancelling them everywhere would be just as true, but the server does not.
    fn negated<'a>(&self, formula: Formula<'a>) -> Formula<'a> {
        match formula {
            Formula::Some(members) => self.every(members.into_iter().map(|member| match member {
                Formula::Not(inner) => *inner,
                other => self.negated(other),
            })),
            Formula::Every(members) if members.is_empty() => NEVER,
            other => Formula::Not(Box::new(other)),
        }
    }

    /// Pulls out what all alternatives have in common, at every level:
    /// `(a and c) or (b and c)` becomes `(a or b) and c`.
    ///
    /// This never helps a proof. The server does it to the query and not to the filter,
    /// and so fails to recognise even an identical filter written the first way.
    fn factored<'a>(&self, formula: Formula<'a>) -> Formula<'a> {
        let cases = match formula {
            Formula::Every(facts) => {
                return self.every(facts.into_iter().map(|fact| self.factored(fact)))
            }
            Formula::Some(cases) => cases,
            other => return other,
        };
        let mut cases: Vec<_> = cases.into_iter().map(|case| self.factored(case)).collect();
        let Some(shortest) = cases.iter().map(facts).min_by_key(|facts| facts.len()) else {
            return NEVER;
        };
        // Looking for each fact in each case is quadratic in the length of a case.
        // Leaving a long one alone is safe: factoring is not needed for soundness.
        if shortest.len() > LONGEST_FACTORED_CASE {
            return Formula::Some(cases);
        }
        let common: Vec<Formula> = shortest
            .iter()
            .filter(|fact| cases.iter().all(|case| facts(case).contains(fact)))
            .cloned()
            .collect();
        if common.is_empty() {
            return Formula::Some(cases);
        }
        for case in &mut cases {
            let whole = std::mem::replace(case, NEVER);
            *case = match whole {
                Formula::Every(facts) => {
                    self.every(facts.into_iter().filter(|fact| !common.contains(fact)))
                }
                // Its only fact is the common one.
                _ => ALWAYS,
            };
        }
        // Equalities that only now stand alone are not joined into a list: a list has to
        // equal a listed filter as a whole, while these are judged one by one.
        self.every(common.into_iter().chain([self.some_apart(cases)]))
    }

    fn field<'a>(&self, path: &'a str, value: &'a Bson) -> Formula<'a> {
        match value {
            Bson::RegularExpression(regex) => Formula::Field(
                path,
                Test::Pattern(Pattern::new(&regex.pattern, &regex.options)),
            ),
            Bson::Document(doc) if doc.keys().next().is_some_and(|k| k.starts_with('$')) => self
                .operators(path, doc)
                .unwrap_or(Formula::Field(path, Test::Unknown(value))),
            _ => Formula::Field(path, Test::Bound(Bound::Equal, value)),
        }
    }

    /// `None` when any operator is unknown or has an operand it should not have.
    fn operators<'a>(&self, path: &'a str, doc: &'a Document) -> Option<Formula<'a>> {
        let mut members = Vec::with_capacity(doc.len());
        for (name, operand) in doc {
            let bound = |bound| Formula::Field(path, Test::Bound(bound, operand));
            members.push(match name.as_str() {
                "$eq" => bound(Bound::Equal),
                "$gt" => bound(Bound::Above),
                "$gte" => bound(Bound::AtLeast),
                "$lt" => bound(Bound::Below),
                "$lte" => bound(Bound::AtMost),
                "$ne" => self.negated(bound(Bound::Equal)),
                "$in" => self.list(path, operand)?,
                "$nin" => self.negated(self.list(path, operand)?),
                "$all" => match operand.as_array()? {
                    items if items.is_empty() => NEVER,
                    items => self.every(items.iter().map(|item| self.field(path, item))),
                },
                "$not" => match operand {
                    Bson::RegularExpression(_) => self.negated(self.field(path, operand)),
                    Bson::Document(inner) if !inner.is_empty() => {
                        self.negated(self.operators(path, inner)?)
                    }
                    _ => return None,
                },
                "$exists" => match truth(operand)? {
                    true => Formula::Field(path, Test::Exists),
                    false => self.negated(Formula::Field(path, Test::Exists)),
                },
                "$type" => Formula::Field(path, Test::HasType(type_codes(operand)?)),
                "$regex" => {
                    let (text, own) = match operand {
                        Bson::String(text) => (text.as_str(), ""),
                        Bson::RegularExpression(r) => (r.pattern.as_str(), r.options.as_str()),
                        _ => return None,
                    };
                    let options = match doc.get("$options") {
                        None => own,
                        Some(Bson::String(options)) if own.is_empty() => options,
                        Some(_) => return None,
                    };
                    Formula::Field(path, Test::Pattern(Pattern::new(text, options)))
                }
                "$options" if doc.contains_key("$regex") => continue,
                "$size" | "$mod" | "$elemMatch" | "$bitsAllSet" | "$bitsAnySet"
                | "$bitsAllClear" | "$bitsAnyClear" | "$geoWithin" | "$geoIntersects" => {
                    Formula::Field(path, Test::Named(name, operand))
                }
                _ => return None,
            });
        }
        Some(self.every(members))
    }

    fn list<'a>(&self, path: &'a str, operand: &'a Bson) -> Option<Formula<'a>> {
        let mut values = Vec::new();
        let mut patterns = Vec::new();
        for item in operand.as_array()? {
            match item {
                Bson::RegularExpression(r) => patterns.push(Pattern::new(&r.pattern, &r.options)),
                other => values.push(other),
            }
        }
        Some(self.among(path, values, patterns))
    }

    fn among<'a>(
        &self,
        path: &'a str,
        mut values: Vec<&'a Bson>,
        mut patterns: Vec<Pattern<'a>>,
    ) -> Formula<'a> {
        values.sort_by(|a, b| self.values.compare(a, b));
        values.dedup_by(|a, b| same_value(self.values, a, b));
        patterns.dedup();
        match (values.as_slice(), patterns.as_slice()) {
            ([], []) => NEVER,
            ([value], []) => Formula::Field(path, Test::Bound(Bound::Equal, value)),
            ([], [_]) => Formula::Field(path, Test::Pattern(patterns.remove(0))),
            _ => Formula::Field(path, Test::Among(Choices { values, patterns })),
        }
    }

    /// `{$in: ["$path", [constants]]}`, alone or inside `$and` or `$or`, also bounds the
    /// path the way an ordinary `$in` does. The ordinary one looks inside arrays too, so
    /// it matches at least as much, which is why only a widened query may use this.
    fn expression<'a>(&self, value: &'a Bson) -> Option<Formula<'a>> {
        let doc = value.as_document().filter(|doc| doc.len() == 1)?;
        let (name, operand) = doc.iter().next()?;
        let operands = operand.as_array()?;
        match (name.as_str(), operands.as_slice()) {
            ("$and", members) => {
                let known: Vec<_> = members.iter().filter_map(|m| self.expression(m)).collect();
                (!known.is_empty()).then(|| self.every(known))
            }
            // Here one member that says nothing leaves nothing to say about the whole.
            ("$or", members) if !members.is_empty() => {
                let known: Option<Vec<_>> = members.iter().map(|m| self.expression(m)).collect();
                known.map(|known| self.some(known))
            }
            ("$in", [Bson::String(path), list]) => {
                let path = path.strip_prefix('$')?;
                let (items, literal) = match list {
                    Bson::Array(items) => (items, false),
                    Bson::Document(doc) if doc.len() == 1 => {
                        (doc.get("$literal")?.as_array()?, true)
                    }
                    _ => return None,
                };
                let usable = |item: &Bson| match item {
                    // Observed not to be used. An array would also be wrong on a dotted
                    // path, where an expression gathers the values it meets into one.
                    Bson::Array(_) | Bson::RegularExpression(_) | Bson::Null => false,
                    _ => literal || is_constant(item),
                };
                if path.is_empty() || path.starts_with('$') || !items.iter().all(usable) {
                    return None;
                }
                Some(self.among(path, items.iter().collect(), Vec::new()))
            }
            _ => None,
        }
    }

    /// The fields a schema requires exist; nothing else in a schema is used.
    fn schema<'a>(&self, key: &'a str, value: &'a Bson) -> Option<Formula<'a>> {
        let required = value.as_document()?.get_array("required").ok()?;
        let mut members = vec![Formula::Opaque(key, value)];
        for name in required {
            let name = name.as_str()?;
            // A schema means the field of exactly this name, not a path into sub-documents.
            if !name.contains('.') && !name.starts_with('$') {
                members.push(Formula::Field(name, Test::Exists));
            }
        }
        Some(self.every(members))
    }
}

/// The parts of a conjunction; anything else is its own only part.
fn facts<'f, 'a>(formula: &'f Formula<'a>) -> &'f [Formula<'a>] {
    match formula {
        Formula::Every(facts) => facts,
        other => std::slice::from_ref(other),
    }
}

/// The operand of `$and`, `$or` and `$nor`, if it is a valid one.
fn clauses(value: &Bson) -> Option<Vec<&Document>> {
    let items = value.as_array().filter(|items| !items.is_empty())?;
    items.iter().map(Bson::as_document).collect()
}

/// Whether an aggregation expression is a plain value: nothing in it names a field, a
/// variable or an operator. Bounded by [`MAX_NESTING`].
fn is_constant(value: &Bson) -> bool {
    match value {
        Bson::String(text) => !text.starts_with('$'),
        Bson::Array(items) => items.iter().all(is_constant),
        Bson::Document(doc) => doc
            .iter()
            .all(|(key, value)| !key.starts_with('$') && is_constant(value)),
        _ => true,
    }
}

fn truth(value: &Bson) -> Option<bool> {
    match value {
        Bson::Boolean(b) => Some(*b),
        Bson::Int32(n) => Some(*n != 0),
        Bson::Int64(n) => Some(*n != 0),
        Bson::Double(n) if !n.is_nan() => Some(*n != 0.0),
        _ => None,
    }
}

/// Stands for "any number" beside the BSON type codes, which are all below it.
const ANY_NUMBER: i32 = 1000;

fn type_codes(operand: &Bson) -> Option<Vec<i32>> {
    let mut codes = match operand {
        Bson::Array(items) if items.is_empty() => return None,
        Bson::Array(items) => items.iter().map(type_code).collect::<Option<Vec<_>>>()?,
        single => vec![type_code(single)?],
    };
    codes.sort_unstable();
    codes.dedup();
    Some(codes)
}

fn type_code(value: &Bson) -> Option<i32> {
    let code = match value {
        Bson::Int32(n) => i64::from(*n),
        Bson::Int64(n) => *n,
        Bson::Double(n) if n.fract() == 0.0 && n.abs() < 1000.0 => *n as i64,
        Bson::String(name) => {
            return Some(match name.as_str() {
                "number" => ANY_NUMBER,
                "double" => 1,
                "string" => 2,
                "object" => 3,
                "array" => 4,
                "binData" => 5,
                "undefined" => 6,
                "objectId" => 7,
                "bool" => 8,
                "date" => 9,
                "null" => 10,
                "regex" => 11,
                "dbPointer" => 12,
                "javascript" => 13,
                "symbol" => 14,
                "javascriptWithScope" => 15,
                "int" => 16,
                "timestamp" => 17,
                "long" => 18,
                "decimal" => 19,
                "minKey" => -1,
                "maxKey" => 127,
                _ => return None,
            })
        }
        _ => return None,
    };
    let code = i32::try_from(code).ok()?;
    (matches!(code, -1 | 1..=19 | 127)).then_some(code)
}

/// Values of different kinds are never related by a range.
#[derive(Clone, Copy, PartialEq)]
enum Kind {
    MinKey,
    Null,
    Number,
    String,
    Document,
    Array,
    Binary,
    ObjectId,
    Boolean,
    Date,
    Timestamp,
    Regex,
    Code,
    MaxKey,
}

/// `None` for the deprecated types, about which nothing was observed.
fn kind(value: &Bson) -> Option<Kind> {
    Some(match value {
        Bson::MinKey => Kind::MinKey,
        Bson::Null => Kind::Null,
        Bson::Int32(_) | Bson::Int64(_) | Bson::Double(_) | Bson::Decimal128(_) => Kind::Number,
        Bson::String(_) => Kind::String,
        Bson::Document(_) => Kind::Document,
        Bson::Array(_) => Kind::Array,
        Bson::Binary(_) => Kind::Binary,
        Bson::ObjectId(_) => Kind::ObjectId,
        Bson::Boolean(_) => Kind::Boolean,
        Bson::DateTime(_) => Kind::Date,
        Bson::Timestamp(_) => Kind::Timestamp,
        Bson::RegularExpression(_) => Kind::Regex,
        Bson::JavaScriptCode(_) => Kind::Code,
        Bson::MaxKey => Kind::MaxKey,
        Bson::JavaScriptCodeWithScope(_)
        | Bson::Symbol(_)
        | Bson::Undefined
        | Bson::DbPointer(_) => return None,
    })
}

fn is_nan(value: &Bson) -> bool {
    match value {
        Bson::Double(n) => n.is_nan(),
        // The five bits after the sign are all set in a decimal NaN, and only there.
        Bson::Decimal128(n) => n.bytes()[15] & 0x7c == 0x7c,
        _ => false,
    }
}

/// Null, or the deprecated type that also stands for a missing field.
fn may_be_missing(value: &Bson) -> bool {
    matches!(value, Bson::Null | Bson::Undefined)
}

fn same_value(values: &impl Values, a: &Bson, b: &Bson) -> bool {
    match (kind(a), kind(b)) {
        (Some(x), Some(y)) => x == y && values.compare(a, b).is_eq(),
        _ => a == b,
    }
}

/// Whether "`have` `w`" proves "`want` `v`", both on one path.
fn bound_proves(values: &impl Values, have: Bound, w: &Bson, want: Bound, v: &Bson) -> bool {
    match (kind(w), kind(v)) {
        (Some(x), Some(y)) if x == y => {}
        (None, None) => return have == want && w == v,
        _ => return false,
    }
    if is_nan(w) || is_nan(v) {
        // NaN is outside every range but its own, and there it only equals itself.
        let strict = |bound| matches!(bound, Bound::Above | Bound::Below);
        return is_nan(w) && is_nan(v) && (have == want || !(strict(have) || strict(want)));
    }
    let order = values.compare(w, v);
    match want {
        Bound::Equal => have == Bound::Equal && order.is_eq(),
        Bound::Above | Bound::AtLeast => {
            matches!(have, Bound::Equal | Bound::Above | Bound::AtLeast)
                && (order.is_gt() || order.is_eq() && (want == Bound::AtLeast || have == want))
        }
        Bound::Below | Bound::AtMost => {
            matches!(have, Bound::Equal | Bound::Below | Bound::AtMost)
                && (order.is_lt() || order.is_eq() && (want == Bound::AtMost || have == want))
        }
    }
}

struct Prover<'v, V> {
    values: &'v V,
    /// Answers already found for a conjunction against a disjunction, by address. That is
    /// the one pair explored along two routes, so without this the work could multiply
    /// with nesting. The formulas are not moved while the prover exists.
    settled: HashMap<(usize, usize), bool>,
}

impl<V: Values> Prover<'_, V> {
    /// Whether `have` proves `want`. The order of the cases matters: it decides which
    /// true implications are found.
    fn implies(&mut self, have: &Formula, want: &Formula) -> bool {
        match (have, want) {
            (_, Formula::Every(wanted)) => wanted.iter().all(|w| self.implies(have, w)),
            // Also covers a query that matches nothing, which proves anything.
            (Formula::Some(cases), _) => cases.iter().all(|case| self.implies(case, want)),
            (Formula::Every(facts), Formula::Some(options)) => {
                let pair = (address(have), address(want));
                if let Some(&answer) = self.settled.get(&pair) {
                    return answer;
                }
                let answer = options.iter().any(|option| self.implies(have, option))
                    || facts.iter().any(|fact| self.implies(fact, want));
                self.settled.insert(pair, answer);
                answer
            }
            (_, Formula::Some(options)) => options.iter().any(|option| self.implies(have, option)),
            // Facts are not combined: one of them has to do it alone.
            (Formula::Every(facts), _) => facts.iter().any(|fact| self.implies(fact, want)),
            (Formula::Field(path, test), Formula::Field(wanted_path, wanted)) => {
                self.test_proves(path, test, wanted_path, wanted)
            }
            (Formula::Not(denied), Formula::Field(path, Test::Exists)) => denies_null(denied, path),
            _ => have == want,
        }
    }

    fn test_proves(&self, path: &str, have: &Test, wanted_path: &str, want: &Test) -> bool {
        if let (Test::Named("$geoWithin", inner), Test::Named(relation, outer)) = (have, want) {
            if (path == wanted_path || GEOMETRY_IGNORES_PATH)
                && self.region_proves(inner, relation, outer)
            {
                return true;
            }
        }
        if path != wanted_path {
            return false;
        }
        match (have, want) {
            (Test::Bound(bound, w), Test::Bound(wanted, v)) => {
                bound_proves(self.values, *bound, w, *wanted, v)
            }
            (Test::Among(list), Test::Bound(wanted, v)) => {
                list.patterns.is_empty()
                    && list
                        .values
                        .iter()
                        .all(|w| bound_proves(self.values, Bound::Equal, w, *wanted, v))
            }
            (Test::Bound(bound, w), Test::Among(list)) => {
                list.patterns.is_empty() && self.bound_is_listed(*bound, w, &list.values)
            }
            (Test::Among(list), Test::Among(wanted)) => {
                list.patterns == wanted.patterns
                    && list.values.len() == wanted.values.len()
                    && list
                        .values
                        .iter()
                        .zip(&wanted.values)
                        .all(|(a, b)| same_value(self.values, a, b))
            }
            (_, Test::Exists) => proves_existence(have),
            _ => have == want,
        }
    }

    fn bound_is_listed(&self, bound: Bound, value: &Bson, list: &[&Bson]) -> bool {
        // The search finds an equal value; whether the bound pins it down is a separate
        // question, answered by the same rule as for a single value.
        list.binary_search_by(|probe| self.values.compare(probe, value))
            .is_ok_and(|at| bound_proves(self.values, bound, value, Bound::Equal, list[at]))
    }

    /// Whether "within `inner`" proves "`relation` `outer`". The engine is asked as if
    /// the inner region were a stored shape.
    fn region_proves(&self, inner: &Bson, relation: &str, outer: &Bson) -> bool {
        let shape = |operand: &Bson, name: &str| {
            let doc = operand.as_document()?;
            doc.get(name).filter(|_| doc.len() == 1).cloned()
        };
        let Some(region) = shape(inner, "$geometry") else {
            return false;
        };
        let comparable = match relation {
            "$geoWithin" => {
                shape(outer, "$geometry").is_some() || shape(outer, "$centerSphere").is_some()
            }
            "$geoIntersects" => OVERLAP_PROVES_INTERSECTION && shape(outer, "$geometry").is_some(),
            _ => false,
        };
        comparable
            && self.values.matches(
                &bson::doc! { "region": region },
                &bson::doc! { "region": { relation: outer.clone() } },
            )
    }
}

fn address(formula: &Formula) -> usize {
    std::ptr::from_ref(formula) as usize
}

fn proves_existence(test: &Test) -> bool {
    match test {
        Test::Bound(bound, value) => {
            let open = matches!(
                (bound, value),
                (Bound::Above | Bound::AtLeast, Bson::MinKey)
                    | (Bound::Below | Bound::AtMost, Bson::MaxKey)
            );
            !may_be_missing(value) && (!open || OPEN_RANGE_PROVES_EXISTENCE)
        }
        Test::Among(list) => !list.values.iter().any(|value| may_be_missing(value)),
        Test::Pattern(_) | Test::Exists | Test::HasType(_) => true,
        // The bit tests are left out only because the server leaves them out.
        Test::Named(name, _) => !name.starts_with("$bits"),
        Test::Unknown(_) => false,
    }
}

/// Whether denying `denied` rules out null, and with it a missing field, at `path`.
fn denies_null(denied: &Formula, path: &str) -> bool {
    let Formula::Field(denied_path, test) = denied else {
        return false;
    };
    let names_null = match test {
        Test::Bound(Bound::Equal, value) => matches!(value, Bson::Null),
        Test::Among(list) => list.values.iter().any(|value| matches!(value, Bson::Null)),
        _ => false,
    };
    names_null && *denied_path == path && (!path.contains('.') || DOTTED_NOT_NULL_PROVES_EXISTENCE)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bson::{bson, doc};
    use std::time::{Duration, Instant};

    /// Enough of an order for these tests: doubles stand for all numbers. The geometry
    /// answer is fixed by each test.
    struct Simple {
        geometry: bool,
    }

    impl Values for Simple {
        fn compare(&self, a: &Bson, b: &Bson) -> Ordering {
            fn number(value: &Bson) -> Option<f64> {
                match value {
                    Bson::Int32(n) => Some(f64::from(*n)),
                    Bson::Int64(n) => Some(*n as f64),
                    Bson::Double(n) => Some(*n),
                    _ => None,
                }
            }
            match (number(a), number(b)) {
                (Some(x), Some(y)) => {
                    let by_value = x.partial_cmp(&y);
                    by_value.unwrap_or_else(|| y.is_nan().cmp(&x.is_nan()))
                }
                _ => {
                    let rank = |v: &Bson| match v {
                        Bson::Null => 0,
                        _ if number(v).is_some() => 1,
                        Bson::String(_) => 2,
                        _ => 3,
                    };
                    let text = || a.to_string().cmp(&b.to_string());
                    rank(a).cmp(&rank(b)).then_with(text)
                }
            }
        }

        fn matches(&self, doc: &Document, filter: &Document) -> bool {
            assert_eq!(doc.keys().next(), filter.keys().next());
            self.geometry
        }
    }

    const NO_GEOMETRY: Simple = Simple { geometry: false };

    #[track_caller]
    fn yes(query: Document, filter: Document) {
        assert!(covers(&query, &filter, &NO_GEOMETRY), "{query} / {filter}");
    }

    #[track_caller]
    fn no(query: Document, filter: Document) {
        assert!(!covers(&query, &filter, &NO_GEOMETRY), "{query} / {filter}");
    }

    #[test]
    fn ranges() {
        yes(doc! {"a": 5}, doc! {"a": {"$gte": 5.0}});
        yes(doc! {"a": {"$gt": 5}}, doc! {"a": {"$gte": 5}});
        no(doc! {"a": {"$gte": 5}}, doc! {"a": {"$gt": 5}});
        no(doc! {"a": {"$gte": 5, "$lte": 5}}, doc! {"a": 5});
        no(doc! {"a": "x"}, doc! {"a": {"$gte": 5}});
        no(doc! {"b": 5}, doc! {"a": 5});
        no(doc! {"a": {"$lt": 5}}, doc! {"a": {"$gt": 1}});
    }

    #[test]
    fn nan_is_only_related_to_itself() {
        yes(doc! {"a": {"$gte": f64::NAN}}, doc! {"a": f64::NAN});
        yes(doc! {"a": {"$gt": f64::NAN}}, doc! {"a": {"$gt": f64::NAN}});
        no(doc! {"a": f64::NAN}, doc! {"a": {"$lt": f64::NAN}});
        no(doc! {"a": f64::NAN}, doc! {"a": {"$lt": 5}});
        no(doc! {"a": 5}, doc! {"a": {"$gte": f64::NAN}});
    }

    #[test]
    fn lists() {
        yes(doc! {"a": 5}, doc! {"a": {"$in": [6, 5]}});
        yes(doc! {"a": {"$in": [5, 6]}}, doc! {"a": {"$gt": 4}});
        yes(
            doc! {"a": {"$in": [6, 5, 5.0]}},
            doc! {"$or": [{"a": 5}, {"a": 6}]},
        );
        no(doc! {"a": {"$in": [5, 6]}}, doc! {"a": {"$in": [4, 5, 6]}});
        no(doc! {"a": 5}, doc! {"a": {"$in": []}});
    }

    #[test]
    fn existence() {
        let exists = || doc! {"a": {"$exists": true}};
        yes(doc! {"a": {"$ne": null}}, exists());
        yes(doc! {"a": {"$nin": [null, 5]}}, exists());
        yes(doc! {"a": {"$type": "null"}}, exists());
        yes(doc! {"$jsonSchema": {"required": ["a"]}}, exists());
        no(doc! {"a": {"$lte": null}}, exists());
        no(doc! {"a": {"$ne": 5}}, exists());
        no(doc! {"a": {"$exists": Bson::Null}}, exists());
        no(
            doc! {"$jsonSchema": {"required": ["a.b"]}},
            doc! {"a.b": {"$exists": true}},
        );
    }

    #[test]
    fn conjunctions_and_alternatives() {
        yes(doc! {"a": 5, "b": 1}, doc! {"a": 5, "$comment": "x"});
        no(doc! {"a": 5}, doc! {"a": 5, "b": 5});
        yes(doc! {}, doc! {});
        no(doc! {}, doc! {"a": 5});
        yes(
            doc! {"$or": [{"a": 5}, {"b": 5}]},
            doc! {"$or": [{"b": {"$gt": 1}}, {"a": 5}]},
        );
        no(doc! {"$or": [{"a": 5}, {"b": 5}]}, doc! {"a": 5});
        // A query that can match nothing.
        yes(doc! {"a": {"$in": []}}, doc! {"b": 5});
    }

    #[test]
    fn common_facts_are_pulled_out_of_the_query_only() {
        let same = || doc! {"$or": [{"a": 5, "c": 5}, {"b": 5, "c": 5}]};
        no(same(), same());
        yes(same(), doc! {"$or": [{"a": 5}, {"b": 5}], "c": 5});
        yes(same(), doc! {"c": 5});
    }

    #[test]
    fn a_filter_is_never_read_as_weaker_than_it_is() {
        let strict = || doc! {"$expr": {"$in": ["$a", [5]]}};
        yes(strict(), doc! {"a": 5});
        yes(strict(), strict());
        // `{a: [5]}` satisfies the query and not the expression.
        no(doc! {"a": 5}, strict());
        no(
            doc! {"a": {"$exists": true}},
            doc! {"$jsonSchema": {"required": ["a"], "minProperties": 3}},
        );
    }

    #[test]
    fn a_negated_clause_is_not_weakened() {
        // Matches `{}`, because the expression does not take a missing field for null.
        no(
            doc! {"$nor": [{"$expr": {"$in": ["$a", [null, 5]]}}]},
            doc! {"a": {"$exists": true}},
        );
    }

    #[test]
    fn the_unknown_proves_only_itself() {
        let strange = || doc! {"a": {"$strange": 1, "$gt": 5}};
        yes(strange(), strange());
        no(strange(), doc! {"a": {"$strange": 1}});
        no(strange(), doc! {"a": {"$exists": true}});
        yes(doc! {"$where": "x", "b": 1}, doc! {"$where": "x"});
        no(doc! {"$and": []}, doc! {"a": 5});
        no(doc! {"$or": 5}, doc! {"$or": 6});
        no(doc! {"a": Bson::Undefined}, doc! {"a": {"$exists": true}});
    }

    #[test]
    fn geometry_is_left_to_the_engine() {
        let region = |name: &str| doc! {"a": {name: {"$geometry": {"type": "Polygon"}}}};
        let circle = doc! {"a": {"$geoWithin": {"$centerSphere": [[0, 0], 1]}}};
        for geometry in [true, false] {
            let values = Simple { geometry };
            let ask = |q: &Document, f: &Document| covers(q, f, &values);
            assert_eq!(ask(&region("$geoWithin"), &circle), geometry);
            assert_eq!(
                ask(&region("$geoWithin"), &region("$geoIntersects")),
                geometry && OVERLAP_PROVES_INTERSECTION
            );
            assert!(!ask(&circle, &region("$geoWithin")));
            assert!(ask(&circle, &circle));
        }
    }

    /// Runs on less stack than a thread normally has. Depth is measured in documents, and
    /// a level of `$or` or `$and` is two: the list and the clause in it.
    #[test]
    fn hostile_nesting() {
        let nested = |levels: usize| {
            let mut query = doc! {"a": 5};
            for level in 0..levels {
                let name = if level % 2 == 0 { "$or" } else { "$and" };
                query = doc! {name: [query, {"a": 5, "b": level as i64}]};
            }
            query
        };
        let filter = doc! {"$or": [
            {"a": {"$gt": 4}},
            {"$and": [{"b": 1}, {"$or": [{"c": 1}, {"d": 1}]}]},
        ]};
        let run = move || {
            assert!(covers(&nested(MAX_NESTING / 2 - 1), &filter, &NO_GEOMETRY));
            assert!(!covers(&nested(MAX_NESTING), &filter, &NO_GEOMETRY));
        };
        let thread = std::thread::Builder::new().stack_size(1 << 20);
        thread.spawn(run).unwrap().join().unwrap();
    }

    #[test]
    fn deep_values() {
        let mut value = bson!(1);
        for _ in 0..MAX_NESTING - 2 {
            value = bson!([value]);
        }
        let doc = doc! {"$where": value.clone()};
        assert!(covers(&doc, &doc, &NO_GEOMETRY));
        let doc = doc! {"$where": [[value]]};
        assert!(!covers(&doc, &doc, &NO_GEOMETRY));
    }

    #[test]
    fn long_queries_stay_cheap() {
        let start = Instant::now();
        let numbers = || 0..20_000;
        let list = doc! {"a": {"$in": numbers().collect::<Vec<i32>>()}};
        assert!(covers(&list, &list, &NO_GEOMETRY));
        let cases: Vec<_> = numbers().map(|n| doc! {"a": {"$gte": n}, "b": n}).collect();
        assert!(covers(
            &doc! {"$or": cases.clone()},
            &doc! {"b": {"$in": numbers().collect::<Vec<i32>>()}},
            &NO_GEOMETRY
        ));
        let long_case: Document = numbers().map(|n| (n.to_string(), bson!(n))).collect();
        assert!(covers(
            &doc! {"$or": [long_case.clone(), long_case]},
            &doc! {"9": 9},
            &NO_GEOMETRY
        ));
        assert!(start.elapsed() < Duration::from_secs(20));
    }
}
