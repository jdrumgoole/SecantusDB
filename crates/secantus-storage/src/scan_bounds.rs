//! Which stretches of an index's entries can hold a document a predicate
//! matches -- the bounds the storage router reads an index between.
//!
//! The rules are mongod's planner's (`secantus-commands`' `explain/bounds.rs`
//! computes the same bounds to PRINT them), with one difference that decides
//! everything here: these bounds SELECT documents, so each has to be a
//! superset of the matches as THIS store keys its entries. The caller always
//! runs the whole filter over what the bounds return; a bound that is too
//! wide costs a read, one that is too narrow loses a document. So where a key
//! cannot be trusted to sort where its value does, a stretch is widened to
//! its type bracket rather than cut:
//!
//! - A string, JavaScript or regex key has no terminator, so inverting it for
//!   a DESCENDING index does not reverse a prefix: inverted, `"s"` still
//!   sorts before `"sa"`. A range end of those types on a descending field is
//!   widened to the bracket. A string end holding NUL is widened everywhere,
//!   because NUL bytes run into the compound separator.
//! - An equality's array operand also bounds by its first element, as
//!   mongod's does, for an array the path makes by walking through one.
//!
//! Every value end is INCLUSIVE, even for `$gt`: a key that only ENCODES
//! equal to the bound (a `Decimal128("0.1")` and a double `0.1` do) is then
//! read and rechecked instead of being skipped.
//!
//! A predicate that matches a MISSING field (`$ne`, `$nin`, `$not`,
//! `$exists: false`, an equality to null) needs every document to have an
//! entry: the caller keeps such predicates off sparse indexes, partial
//! indexes it does not imply, and dotted multikey paths
//! (`predicate_may_match_missing`).

use bson::{Bson, Document};
use secantus_core::sortkey::encode_value;

/// A value as a bound: its ascending sort key (what stretches are compared
/// and intersected by) and the value itself (what an index key
/// bounds are made from, [`to_key_spans`]). Equal when their sort keys are.
#[derive(Clone, Debug)]
pub(crate) struct EndKey {
    pub sort: Vec<u8>,
    pub value: Bson,
}

impl PartialEq for EndKey {
    fn eq(&self, other: &Self) -> bool {
        self.sort == other.sort
    }
}

impl Eq for EndKey {}

/// One end of a stretch, in ASCENDING key order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum End {
    /// The edge of a type rank: as a low end, every key of that rank and
    /// above; as a high end, every key below that rank.
    Floor(u8),
    /// A value's ascending key: as either end, inclusive.
    Key(EndKey),
}

/// A stretch of keys, low to high; `None` is unbounded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Stretch {
    pub lo: Option<End>,
    pub hi: Option<End>,
}

impl Stretch {
    fn all() -> Self {
        Stretch { lo: None, hi: None }
    }

    fn point(key: EndKey) -> Self {
        Stretch {
            lo: Some(End::Key(key.clone())),
            hi: Some(End::Key(key)),
        }
    }

    fn bracket(rank: u8) -> Self {
        Stretch {
            lo: Some(End::Floor(rank)),
            hi: Some(End::Floor(rank + 1)),
        }
    }

    /// The single key this stretch is, when it is one.
    pub fn as_point(&self) -> Option<&[u8]> {
        match (&self.lo, &self.hi) {
            (Some(End::Key(a)), Some(End::Key(b))) if a == b => Some(&a.sort),
            _ => None,
        }
    }

    /// Where the stretch starts, as bytes every key it holds is at or above.
    fn lo_pos(&self) -> Vec<u8> {
        match &self.lo {
            None => Vec::new(),
            Some(End::Floor(r)) => vec![*r],
            Some(End::Key(k)) => k.sort.clone(),
        }
    }

    /// Where it ends, as bytes every key it holds is below (`None`: never).
    /// A key end takes the key's extensions too (`k` then `0xff`): no key
    /// holds `0xff` after a value's own bytes, see `to_key_spans`.
    fn hi_pos(&self) -> Option<Vec<u8>> {
        match &self.hi {
            None => None,
            Some(End::Floor(r)) => Some(vec![*r]),
            Some(End::Key(k)) => {
                let mut b = k.sort.clone();
                b.push(0xFF);
                Some(b)
            }
        }
    }

    /// Where a low or a high end stands among the values themselves: a value
    /// follows the edge of its own rank, and a string comes before the
    /// strings it starts, which [`Stretch::hi_pos`] counts as its own.
    fn order(end: &End) -> (&[u8], bool) {
        match end {
            End::Floor(r) => (std::slice::from_ref(r), false),
            End::Key(k) => (&k.sort, true),
        }
    }

    fn is_empty(&self) -> bool {
        self.hi_pos().is_some_and(|hi| self.lo_pos() >= hi)
    }

    fn intersect(&self, other: &Stretch) -> Option<Stretch> {
        let lo = if self.lo_pos() >= other.lo_pos() {
            self.lo.clone()
        } else {
            other.lo.clone()
        };
        let hi = match (self.hi_pos(), other.hi_pos()) {
            (None, _) => other.hi.clone(),
            (_, None) => self.hi.clone(),
            (Some(a), Some(b)) => {
                if a <= b {
                    self.hi.clone()
                } else {
                    other.hi.clone()
                }
            }
        };
        let out = Stretch { lo, hi };
        (!out.is_empty()).then_some(out)
    }
}

/// What a predicate bounds an index to.
#[derive(Clone, Debug)]
pub(crate) struct Bounds {
    pub stretches: Vec<Stretch>,
    /// A wide read (a negation, a type, the whole index): kept for a field
    /// no narrower predicate of the filter can route.
    pub broad: bool,
}

impl Bounds {
    /// Every stretch is one key that is neither null nor a document or an
    /// array: on a multikey index a document then comes out at the first of
    /// those keys it has, which is where mongod's scan returns it.
    pub fn scalar_points(&self) -> bool {
        let (null, doc, arr) = (rank(&Bson::Null), rank_doc(), rank_array());
        !self.stretches.is_empty()
            && self.stretches.iter().all(|s| {
                s.as_point().is_some_and(
                    |k| !matches!(k.first(), Some(r) if *r == null || *r == doc || *r == arr),
                )
            })
    }
}

impl Bounds {
    /// The one value the field may take, when there is but one.
    pub fn one_value(&self) -> Option<&Bson> {
        match self.values()?.as_slice() {
            [v] => Some(v),
            _ => None,
        }
    }

    /// The values the field may take, when they are a list of them.
    pub fn values(&self) -> Option<Vec<&Bson>> {
        self.stretches
            .iter()
            .map(|s| match (&s.lo, s.as_point()) {
                (Some(End::Key(k)), Some(_)) => Some(&k.value),
                _ => None,
            })
            .collect()
    }

    /// Whether a NULL, or a missing field, is within the bounds.
    pub fn holds_null(&self) -> bool {
        let null = Stretch::bracket(rank(&Bson::Null));
        self.stretches.iter().any(|s| s.intersect(&null).is_some())
    }

    /// The least and the greatest value of a class within the bounds, each
    /// `None` when a value of it may be past every one named. A stretch that
    /// starts at a value outside the class holds none of the class (a range
    /// stays within its operand's type).
    pub fn ends(&self, class: impl Fn(&Bson) -> bool) -> (Option<&Bson>, Option<&Bson>) {
        let outside = |e: &Option<End>| matches!(e, Some(End::Key(k)) if !class(&k.value));
        let of: Vec<&Stretch> = self
            .stretches
            .iter()
            .filter(|s| !outside(&s.lo) && !outside(&s.hi))
            .collect();
        let pick = |low: bool| {
            let mut found: Option<&EndKey> = None;
            for s in &of {
                let Some(End::Key(k)) = (if low { &s.lo } else { &s.hi }) else {
                    return None;
                };
                if found.is_none_or(|f| (k.sort < f.sort) == low) {
                    found = Some(k);
                }
            }
            found.map(|k| &k.value)
        };
        (pick(true), pick(false))
    }

    /// Every stretch ends at a value on both sides.
    pub fn closed(&self) -> bool {
        self.stretches
            .iter()
            .all(|s| matches!((&s.lo, &s.hi), (Some(End::Key(_)), Some(End::Key(_)))))
    }
}

/// The type rank of a value's key.
pub(crate) fn rank(v: &Bson) -> u8 {
    encode_value(v, None).map(|k| k[0]).unwrap_or(0)
}

fn rank_number() -> u8 {
    rank(&Bson::Int32(0))
}

fn rank_string() -> u8 {
    rank(&Bson::String(String::new()))
}

pub(crate) fn rank_doc() -> u8 {
    rank(&Bson::Document(Document::new()))
}

pub(crate) fn rank_array() -> u8 {
    rank(&Bson::Array(Vec::new()))
}

fn rank_regex() -> u8 {
    rank(&Bson::RegularExpression(bson::Regex {
        pattern: String::new(),
        options: String::new(),
    }))
}

fn rank_js() -> u8 {
    rank(&Bson::JavaScriptCode(String::new()))
}

/// The ranks whose keys have no terminator (see the module notes).
pub(crate) fn open_ended_rank(r: u8) -> bool {
    r == rank_string() || r == rank_js() || r == rank_regex()
}

fn key(v: &Bson) -> Option<EndKey> {
    // Ordered as the index the bounds are for orders it: under the query's
    // collation, which is its index's (RM-094).
    Some(EndKey {
        sort: crate::with_query_collation(|c| encode_value(v, c)).ok()?,
        value: v.clone(),
    })
}

fn is_nan(v: &Bson) -> bool {
    match v {
        Bson::Double(d) => d.is_nan(),
        Bson::Decimal128(d) => d.to_string().to_lowercase().contains("nan"),
        _ => false,
    }
}

/// Whether a key of `v` sorts where `v` does among the other values of its
/// rank, so that it can END a range.
fn trusted_end(v: &Bson, desc: bool) -> bool {
    if key(v).is_none() {
        return false;
    }
    match v {
        Bson::String(s) => !s.contains('\0') && !desc,
        Bson::JavaScriptCode(s) => !s.contains('\0') && !desc,
        Bson::JavaScriptCodeWithScope(c) => !c.code.contains('\0') && !desc,
        Bson::RegularExpression(_) => !desc,
        Bson::Symbol(_) | Bson::Undefined | Bson::DbPointer(_) => false,
        _ => true,
    }
}

/// `[v, rest of its rank]` for `$gt` / `$gte`, `[its rank, v]` for `$lt` /
/// `$lte`. `None` for an operand that bounds nothing here.
fn range(op: &str, v: &Bson, desc: bool) -> Option<Vec<Stretch>> {
    match v {
        Bson::MinKey | Bson::MaxKey => return Some(vec![Stretch::all()]),
        // Only null itself, and a missing field, compare equal to null.
        Bson::Null => return Some(vec![Stretch::point(key(v)?)]),
        Bson::Array(_)
        | Bson::RegularExpression(_)
        | Bson::Undefined
        | Bson::Symbol(_)
        | Bson::DbPointer(_) => return None,
        _ => {}
    }
    let k = key(v)?;
    let r = k.sort[0];
    let lower = op == "$gt" || op == "$gte";
    let end = if trusted_end(v, desc) {
        End::Key(k)
    } else if lower {
        End::Floor(r)
    } else {
        End::Floor(r + 1)
    };
    Some(vec![if lower {
        Stretch {
            lo: Some(end),
            hi: Some(End::Floor(r + 1)),
        }
    } else {
        Stretch {
            lo: Some(End::Floor(r)),
            hi: Some(end),
        }
    }])
}

/// mongod's literal prefix of a regex: `^` and then plain characters, with
/// no flags and no alternation anywhere. `None`: no prefix bounds it.
fn regex_prefix(pattern: &str, options: &str) -> Option<String> {
    if !options.is_empty() || pattern.contains('|') {
        return None;
    }
    let rest = pattern.strip_prefix('^')?;
    let chars: Vec<char> = rest.chars().collect();
    let mut prefix = String::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let literal = if c == '\\' {
            match chars.get(i + 1) {
                Some(n) if !n.is_alphanumeric() && *n != '\0' => {
                    i += 1;
                    *n
                }
                _ => break,
            }
        } else if ".*+?|()[]{}^$\0".contains(c) {
            break;
        } else {
            c
        };
        // A quantifier makes the character before it optional.
        if matches!(chars.get(i + 1), Some('*' | '?' | '{')) {
            break;
        }
        prefix.push(literal);
        i += 1;
    }
    (!prefix.is_empty()).then_some(prefix)
}

/// The strings a regex can match, and a stored regex equal to it.
fn regex(pattern: &str, options: &str, desc: bool) -> Option<(Vec<Stretch>, bool)> {
    let re = Bson::RegularExpression(bson::Regex {
        pattern: pattern.to_string(),
        options: options.to_string(),
    });
    let strings = rank_string();
    let mut broad = true;
    let mut text = Stretch::bracket(strings);
    // A collation's keys do not keep a prefix's strings together: under one
    // the regex reads every string (RM-094).
    if let Some(prefix) = regex_prefix(pattern, options).filter(|_| !crate::query_collated()) {
        let mut next: Vec<char> = prefix.chars().collect();
        let last = next.pop()?;
        let bumped = (last as u32 + 1..=char::MAX as u32).find_map(char::from_u32);
        if let Some(b) = bumped {
            next.push(b);
            let lo = Bson::String(prefix);
            let hi = Bson::String(next.into_iter().collect());
            if trusted_end(&lo, desc) && trusted_end(&hi, desc) {
                text = Stretch {
                    lo: Some(End::Key(key(&lo)?)),
                    hi: Some(End::Key(key(&hi)?)),
                };
                broad = false;
            }
        }
    }
    Some((vec![text, Stretch::point(key(&re)?)], broad))
}

/// An equality's keys.
fn equality(v: &Bson, desc: bool) -> Option<(Vec<Stretch>, bool)> {
    match v {
        Bson::RegularExpression(re) => regex(&re.pattern, &re.options, desc),
        Bson::Array(items) => {
            // The whole array, and (as mongod bounds it) its first element:
            // `{"p.q": [1, 2]}` can match an array the path makes from
            // `{p: [{q: 1}, {q: 2}]}`, whose entries are 1 and 2.
            // An empty array's entry is `undefined` (mongod's key for one),
            // which its bounds name in the place of a first element.
            let mut out = vec![Stretch::point(key(v)?)];
            match items.first() {
                Some(first) => out.push(Stretch::point(key(first)?)),
                None => out.push(Stretch::point(key(&Bson::Undefined)?)),
            }
            Some((out, false))
        }
        Bson::Undefined | Bson::Symbol(_) | Bson::DbPointer(_) => None,
        _ => Some((vec![Stretch::point(key(v)?)], false)),
    }
}

/// The complement of one range, for `$not`. The inner range is EXACT here
/// (exclusive where the operator is), so its complement keeps every value
/// the operator rejects; then its value end is made inclusive. `None`: no
/// range this can complement, and the caller reads the whole index.
fn not_range(op: &str, v: &Bson, desc: bool) -> Option<Vec<Stretch>> {
    if is_nan(v) || !trusted_end(v, false) {
        return None;
    }
    if matches!(
        v,
        Bson::Null
            | Bson::MinKey
            | Bson::MaxKey
            | Bson::Array(_)
            | Bson::RegularExpression(_)
            | Bson::JavaScriptCode(_)
            | Bson::JavaScriptCodeWithScope(_)
    ) {
        return None;
    }
    let k = key(v)?;
    let r = k.sort[0];
    let end = if trusted_end(v, desc) {
        End::Key(k)
    } else {
        // On a descending field the value cannot cut its bracket: keep it.
        if op == "$gt" || op == "$gte" {
            End::Floor(r + 1)
        } else {
            End::Floor(r)
        }
    };
    let mut out = if op == "$gt" || op == "$gte" {
        vec![
            Stretch {
                lo: None,
                hi: Some(end),
            },
            Stretch {
                lo: Some(End::Floor(r + 1)),
                hi: None,
            },
        ]
    } else {
        vec![
            Stretch {
                lo: None,
                hi: Some(End::Floor(r)),
            },
            Stretch {
                lo: Some(end),
                hi: None,
            },
        ]
    };
    // A range never matches NaN, so its complement always does.
    if r == rank_number() {
        out.push(Stretch::point(key(&Bson::Double(f64::NAN))?));
    }
    Some(out)
}

/// `$type`'s argument as the ranks it reads, or the whole index.
fn type_ranks(spec: &Bson) -> Option<Vec<Stretch>> {
    let items: Vec<&Bson> = match spec {
        Bson::Array(a) => a.iter().collect(),
        other => vec![other],
    };
    let mut out = Vec::new();
    for item in items {
        let code: i64 = match item {
            Bson::String(s) => match s.as_str() {
                "double" | "int" | "long" | "decimal" | "number" => 1,
                "string" => 2,
                "object" => 3,
                "array" => 4,
                "binData" => 5,
                "objectId" => 7,
                "bool" => 8,
                "date" => 9,
                "null" => 10,
                "regex" => 11,
                "javascript" | "javascriptWithScope" => 13,
                "timestamp" => 17,
                "minKey" => -1,
                "maxKey" => 127,
                _ => return None,
            },
            Bson::Int32(n) => *n as i64,
            Bson::Int64(n) => *n,
            Bson::Double(d) if d.fract() == 0.0 => *d as i64,
            _ => return None,
        };
        let one = |v: Bson| Stretch::bracket(rank(&v));
        out.push(match code {
            1 | 16 | 18 | 19 => one(Bson::Int32(0)),
            2 => one(Bson::String(String::new())),
            3 => one(Bson::Document(Document::new())),
            // An array field is read through its elements and its whole-array
            // key alike: every key of the index can be one.
            4 => return Some(vec![Stretch::all()]),
            5 => one(Bson::Binary(bson::Binary {
                subtype: bson::spec::BinarySubtype::Generic,
                bytes: Vec::new(),
            })),
            7 => one(Bson::ObjectId(bson::oid::ObjectId::from_bytes([0; 12]))),
            8 => one(Bson::Boolean(false)),
            9 => one(Bson::DateTime(bson::DateTime::from_millis(0))),
            10 => Stretch::point(key(&Bson::Null)?),
            11 => Stretch::bracket(rank_regex()),
            13 | 15 => Stretch::bracket(rank_js()),
            17 => one(Bson::Timestamp(bson::Timestamp {
                time: 0,
                increment: 0,
            })),
            -1 => Stretch::point(key(&Bson::MinKey)?),
            127 => Stretch::point(key(&Bson::MaxKey)?),
            _ => return None,
        });
    }
    (!out.is_empty()).then_some(out)
}

/// Pairwise overlaps of two lists.
fn intersect(a: &[Stretch], b: &[Stretch]) -> Vec<Stretch> {
    let mut out = Vec::new();
    for x in a {
        for y in b {
            if let Some(i) = x.intersect(y) {
                out.push(i);
            }
        }
    }
    out
}

/// One operator's stretches, and whether they are a wide read.
fn operator(op: &str, arg: &Bson, whole: &Document, desc: bool) -> Option<(Vec<Stretch>, bool)> {
    match op {
        "$eq" => equality(arg, desc),
        "$gt" | "$gte" | "$lt" | "$lte" => range(op, arg, desc).map(|s| (s, false)),
        "$in" => {
            let mut out = Vec::new();
            let mut broad = false;
            for item in arg.as_array()? {
                let (s, b) = equality(item, desc)?;
                out.extend(s);
                broad |= b;
            }
            Some((out, broad))
        }
        // Each matches where the value is absent or unequal, which can be
        // anywhere in the index.
        "$ne" | "$nin" => Some((vec![Stretch::all()], true)),
        "$not" => {
            let inner = match arg {
                Bson::Document(d) if d.len() == 1 => d,
                _ => return Some((vec![Stretch::all()], true)),
            };
            let (iop, iv) = inner.iter().next()?;
            match iop.as_str() {
                "$gt" | "$gte" | "$lt" | "$lte" => Some((
                    not_range(iop, iv, desc).unwrap_or_else(|| vec![Stretch::all()]),
                    true,
                )),
                _ => Some((vec![Stretch::all()], true)),
            }
        }
        "$exists" => {
            let present = match arg {
                Bson::Boolean(b) => *b,
                Bson::Null => false,
                Bson::Int32(n) => *n != 0,
                Bson::Int64(n) => *n != 0,
                Bson::Double(d) => *d != 0.0,
                _ => true,
            };
            if present {
                Some((vec![Stretch::all()], true))
            } else {
                // A missing field is keyed as null.
                Some((vec![Stretch::point(key(&Bson::Null)?)], false))
            }
        }
        "$type" => type_ranks(arg).map(|s| (s, true)),
        "$mod" => Some((vec![Stretch::bracket(rank_number())], true)),
        "$regex" => {
            let (pattern, mut options) = match arg {
                Bson::String(s) => (s.clone(), String::new()),
                Bson::RegularExpression(re) => (re.pattern.clone(), re.options.clone()),
                _ => return None,
            };
            if let Ok(o) = whole.get_str("$options") {
                options = o.to_string();
            }
            regex(&pattern, &options, desc)
        }
        "$all" => {
            // Every element has to be there, so any one bounds it.
            let first = arg.as_array()?.first()?;
            if matches!(first, Bson::Document(d) if d.keys().any(|k| k.starts_with('$'))) {
                return None;
            }
            equality(first, desc)
        }
        "$elemMatch" => {
            // The value form: every operator holds of the SAME element, so
            // their stretches intersect even on a multikey index.
            let inner = arg.as_document()?;
            if inner.is_empty() || inner.keys().any(|k| !k.starts_with('$')) {
                return None;
            }
            // A nested `$elemMatch` tests an element that is itself an
            // array, whose key is that whole array, not its values.
            if inner.contains_key("$elemMatch") {
                return None;
            }
            let (list, broad) = operators(inner, false, desc)?;
            Some((list, broad))
        }
        _ => None,
    }
}

/// The operators of one operator document. Each is a condition every match
/// meets, so one that bounds nothing is left out. On a multikey index two
/// operators can be met by different elements, so only one is used.
fn operators(d: &Document, multikey: bool, desc: bool) -> Option<(Vec<Stretch>, bool)> {
    let mut picked: Option<(Vec<Stretch>, bool)> = None;
    for (op, arg) in d {
        if op == "$options" {
            continue;
        }
        let Some((list, broad)) = operator(op, arg, d, desc) else {
            continue;
        };
        picked = Some(match picked {
            None => (list, broad),
            Some((have, have_broad)) if multikey => {
                // The narrower of the two.
                if have_broad && !broad {
                    (list, broad)
                } else {
                    (have, have_broad)
                }
            }
            Some((have, have_broad)) => (intersect(&have, &list), have_broad && broad),
        });
    }
    picked
}

/// The bounds `pred` -- a field's value in a filter, an equality or an
/// operator document -- puts on an index of that field. `None`: the
/// predicate bounds nothing here and the caller reads another way.
pub(crate) fn for_predicate(pred: &Bson, multikey: bool, desc: bool) -> Option<Bounds> {
    let (stretches, broad) = match pred {
        Bson::Document(d) if !d.is_empty() && d.keys().all(|k| k.starts_with('$')) => {
            operators(d, multikey, desc)?
        }
        // A document with an operator among plain fields is not a query.
        Bson::Document(d) if d.keys().any(|k| k.starts_with('$')) => return None,
        other => equality(other, desc)?,
    };
    let stretches: Vec<Stretch> = stretches.into_iter().filter(|s| !s.is_empty()).collect();
    Some(Bounds { stretches, broad })
}

/// The stretches of either list, low to high, overlaps merged.
fn union(mut all: Vec<Stretch>) -> Vec<Stretch> {
    all.retain(|s| !s.is_empty());
    all.sort_by_key(Stretch::lo_pos);
    let mut out: Vec<Stretch> = Vec::with_capacity(all.len());
    for s in all {
        match out.last_mut() {
            // `'foo'` and `'foobar'` are two points: the index key of the
            // first has an end of its own, before the second's.
            Some(last)
                if match (&last.hi, &s.lo) {
                    (None, _) | (_, None) => true,
                    (Some(h), Some(l)) => Stretch::order(l) <= Stretch::order(h),
                } =>
            {
                let further = match (&last.hi, &s.hi) {
                    (None, _) => false,
                    (_, None) => true,
                    (Some(a), Some(b)) => Stretch::order(b) > Stretch::order(a),
                };
                if further {
                    last.hi = s.hi;
                }
            }
            _ => out.push(s),
        }
    }
    out
}

/// The bounds a whole filter puts on the scalar `field`: the overlap of what
/// its clauses do, an `$or`'s being those of its arms together. So
/// `(f > a or f = 'infinity') and (f < b or f = '-infinity')`, how the
/// PostgreSQL server spells a range of timestamps, is one stretch from `a` to
/// `b`. `None`: some value is as good as another.
pub(crate) fn for_filter(filter: &Document, field: &str, desc: bool) -> Option<Bounds> {
    let mut have: Option<Bounds> = None;
    let mut and = |b: Option<Bounds>| {
        have = match (have.take(), b) {
            (Some(a), Some(b)) => Some(Bounds {
                stretches: intersect(&a.stretches, &b.stretches),
                broad: a.broad && b.broad,
            }),
            (a, b) => a.or(b),
        };
    };
    for (k, v) in filter {
        match (k.as_str(), v) {
            ("$and", Bson::Array(conjuncts)) => {
                for c in conjuncts.iter().filter_map(Bson::as_document) {
                    and(for_filter(c, field, desc));
                }
            }
            ("$or", Bson::Array(arms)) => {
                let arms: Option<Vec<Bounds>> = arms
                    .iter()
                    .map(|a| for_filter(a.as_document()?, field, desc))
                    .collect();
                and(arms.filter(|a| !a.is_empty()).map(|arms| Bounds {
                    broad: arms.iter().any(|b| b.broad),
                    stretches: union(arms.into_iter().flat_map(|b| b.stretches).collect()),
                }));
            }
            (k, v) if k == field => and(for_predicate(v, false, desc)),
            _ => {}
        }
    }
    have
}

/// One stretch of an index's entries as stored: from `lo` (inclusive) to
/// `hi` (exclusive), on the key bytes of the field.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Span {
    pub lo: Option<Vec<u8>>,
    pub hi: Option<Vec<u8>>,
}

/// The byte that starts the index keys of sort-key type rank `rank`
/// ([`secantus_core::index_key::class`]), or `0xFF` past the last rank: the
/// edge of the rank's bracket in an index's order.
pub(crate) fn ks_floor_byte(rank: u8) -> u8 {
    use secantus_core::index_key::class;
    match rank {
        0 | 1 => class::MIN_KEY,
        2 => class::NULL,
        3 => class::NAN,
        4 => class::TEXT,
        5 => class::DOCUMENT,
        6 => class::ARRAY,
        7 => class::BINARY,
        8 => class::OBJECT_ID,
        9 => class::FALSE,
        10 => class::DATE,
        11 => class::TIMESTAMP,
        12 => class::REGEX,
        13 => class::CODE,
        14 => class::SCOPED_CODE,
        15 => class::MAX_KEY,
        _ => 0xFF,
    }
}

/// Whether a class byte starts a key with no terminator of its own
/// in this store's order -- the ranks [`open_ended_rank`] names.
pub(crate) fn open_ended_ks(class_byte: u8) -> bool {
    use secantus_core::index_key::class;
    matches!(class_byte, class::TEXT | class::CODE | class::REGEX)
}

/// The spans of `bounds` on the field at `pos` of an index whose entries are
/// index keys (`shape`), low to high in the order the entries are stored,
/// overlaps merged. Each span's bytes are the field's own: the caller puts
/// the index key of the equality columns before it (`KeyShape::prefix`).
/// A value end is the field's bytes (inverted when it is descending);
/// a high end takes its extensions too (`+ 0xFF`: no entry holds `0xFF`
/// after a value's own bytes, whose type byte, escapes and terminators are
/// all below it). `None` when a bound's value cannot be keyed: the caller
/// reads another way.
pub(crate) fn to_key_spans(
    bounds: &Bounds,
    dir: i32,
    shape: &crate::ixkeys::KeyShape,
    pos: usize,
) -> Option<Vec<Span>> {
    let floor = |r: u8| -> Vec<u8> {
        // An index that keys BinData as `bytea`-ordered text holds it under
        // the string type byte: its bracket starts there.
        let c = if r == 7 && shape.bytes_order() {
            ks_floor_byte(4)
        } else {
            ks_floor_byte(r)
        };
        if dir == -1 {
            vec![(!c).wrapping_add(1)]
        } else {
            vec![c]
        }
    };
    let low = |e: &End| -> Option<Vec<u8>> {
        Some(match e {
            End::Floor(r) => floor(*r),
            End::Key(k) => shape.field_bytes(pos, &k.value).ok()?,
        })
    };
    let high = |e: &End| -> Option<Vec<u8>> {
        Some(match e {
            End::Floor(r) => floor(*r),
            End::Key(k) => {
                let mut b = shape.field_bytes(pos, &k.value).ok()?;
                b.push(0xFF);
                b
            }
        })
    };
    let mut spans: Vec<Span> = Vec::with_capacity(bounds.stretches.len());
    for s in &bounds.stretches {
        let (lo_end, hi_end) = if dir == -1 {
            (&s.hi, &s.lo)
        } else {
            (&s.lo, &s.hi)
        };
        let lo = match lo_end {
            Some(e) => Some(low(e)?),
            None => None,
        };
        let hi = match hi_end {
            Some(e) => Some(high(e)?),
            None => None,
        };
        spans.push(Span { lo, hi });
    }
    spans.retain(|s| match (&s.lo, &s.hi) {
        (Some(l), Some(h)) => l < h,
        _ => true,
    });
    spans.sort_by(|a, b| a.lo.cmp(&b.lo));
    let mut out: Vec<Span> = Vec::new();
    for s in spans {
        if let Some(last) = out.last_mut() {
            let touches = match (&last.hi, &s.lo) {
                (None, _) => true,
                (Some(_), None) => true,
                (Some(h), Some(l)) => l <= h,
            };
            if touches {
                last.hi = match (&last.hi, &s.hi) {
                    (None, _) | (_, None) => None,
                    (Some(a), Some(b)) => Some(a.max(b).clone()),
                };
                continue;
            }
        }
        out.push(s);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bson::doc;

    fn bounds(pred: Bson) -> Bounds {
        for_predicate(&pred, false, false).expect("bounds")
    }

    #[test]
    fn negations_read_everything() {
        for pred in [
            Bson::Document(doc! {"$ne": 5}),
            Bson::Document(doc! {"$nin": [1, 2]}),
            Bson::Document(doc! {"$not": {"$eq": 5}}),
            Bson::Document(doc! {"$exists": true}),
            Bson::Document(doc! {"$type": "array"}),
        ] {
            let b = bounds(pred);
            assert!(b.broad);
            let shape = crate::ixkeys::KeyShape::new(
                &doc! {"a": 1},
                None,
                secantus_core::order::BinDataOrder::Mongod,
            );
            assert_eq!(
                to_key_spans(&b, 1, &shape, 0).unwrap(),
                vec![Span { lo: None, hi: None }]
            );
        }
    }

    /// `p = 'foo' or p = 'foobar'`: the second starts with the first, and
    /// was taken for a part of it, so its rows were never read.
    #[test]
    fn a_string_does_not_cover_the_strings_it_starts() {
        let arms = doc! {"$or": [
            {"p": "foo"},
            {"p": {"$gte": "foob", "$lt": "fooc"}},
            {"p": "zoo"},
        ]};
        let b = for_filter(&arms, "p", false).expect("bounds");
        assert_eq!(b.stretches.len(), 3);
        let shape = crate::ixkeys::KeyShape::new(
            &doc! {"p": 1},
            None,
            secantus_core::order::BinDataOrder::Mongod,
        );
        let spans = to_key_spans(&b, 1, &shape, 0).unwrap();
        for v in ["foo", "foob", "foobar", "zoo"] {
            let k = shape.field_bytes(0, &Bson::String(v.into())).unwrap();
            assert!(
                spans.iter().any(|s| s.lo.as_ref().is_none_or(|l| *l <= k)
                    && s.hi.as_ref().is_none_or(|h| k < *h)),
                "{v}"
            );
        }
        // Overlapping ranges are one stretch, to the further end.
        let b = for_filter(
            &doc! {"$or": [
                {"p": {"$gte": "a", "$lte": "foo"}},
                {"p": {"$gte": "b", "$lte": "foobar"}},
            ]},
            "p",
            false,
        )
        .expect("bounds");
        assert_eq!(b.stretches.len(), 1);
        assert_eq!(
            b.stretches[0].hi,
            Some(End::Key(key(&Bson::String("foobar".into())).unwrap()))
        );
    }

    #[test]
    fn a_complement_keeps_the_bound_and_nan() {
        let b = bounds(Bson::Document(doc! {"$not": {"$gt": 2}}));
        let two = key(&Bson::Int32(2)).unwrap();
        let nan = key(&Bson::Double(f64::NAN)).unwrap();
        // [open, 2] (2 itself is not > 2), then from the strings on.
        assert!(b.stretches.contains(&Stretch {
            lo: None,
            hi: Some(End::Key(two))
        }));
        assert!(b.stretches.contains(&Stretch::point(nan)));
    }

    #[test]
    fn a_range_end_is_inclusive_at_any_exponent() {
        let b = bounds(Bson::Document(doc! {"$gt": 2}));
        let two = key(&Bson::Int32(2)).unwrap();
        assert_eq!(b.stretches[0].lo, Some(End::Key(two)));
        assert_eq!(b.stretches.len(), 1);
        // Number-key format 2 keys every exponent in order.
        let big = key(&Bson::Double(1e200)).unwrap();
        let b = bounds(Bson::Document(doc! {"$gt": 1e200}));
        assert_eq!(b.stretches[0].lo, Some(End::Key(big)));
    }

    #[test]
    fn a_descending_string_range_is_its_bracket() {
        let b = for_predicate(&Bson::Document(doc! {"$gt": "s"}), false, true).unwrap();
        assert_eq!(b.stretches[0].lo, Some(End::Floor(rank_string())));
        // A point is still a point: an equal key is inside it either way.
        let b = for_predicate(&Bson::String("s".into()), false, true).unwrap();
        assert!(b.stretches[0].as_point().is_some());
    }

    #[test]
    fn a_prefix_regex_needs_no_alternation() {
        let b = bounds(Bson::Document(doc! {"$regex": "^s0"}));
        assert!(!b.broad);
        let b = bounds(Bson::Document(doc! {"$regex": "^s|t"}));
        assert!(b.broad);
        assert_eq!(b.stretches[0], Stretch::bracket(rank_string()));
        let b = bounds(Bson::Document(doc! {"$regex": "^s", "$options": "i"}));
        assert!(b.broad);
    }

    #[test]
    fn elem_match_intersects_and_all_uses_one_element() {
        let b = for_predicate(
            &Bson::Document(doc! {"$elemMatch": {"$gt": 4, "$lt": 6}}),
            true,
            false,
        )
        .unwrap();
        let four = key(&Bson::Int32(4)).unwrap();
        let six = key(&Bson::Int32(6)).unwrap();
        assert_eq!(
            b.stretches[0],
            Stretch {
                lo: Some(End::Key(four)),
                hi: Some(End::Key(six))
            }
        );
        let b = for_predicate(&Bson::Document(doc! {"$all": [5, 6]}), true, false).unwrap();
        assert!(b.scalar_points());
    }

    /// The values (of the entries written for `values`, one each) whose
    /// index key falls inside any of `spans`.
    fn inside(shape: &crate::ixkeys::KeyShape, spans: &[Span], values: &[Bson]) -> Vec<Bson> {
        values
            .iter()
            .enumerate()
            .filter(|(i, v)| {
                let key = shape
                    .entry(
                        std::slice::from_ref(v),
                        &crate::RecordId::Long(*i as i64 + 1),
                    )
                    .unwrap()
                    .key;
                spans.iter().any(|s| {
                    s.lo.as_ref().is_none_or(|l| key >= *l)
                        && s.hi.as_ref().is_none_or(|h| key < *h)
                })
            })
            .map(|(_, v)| v.clone())
            .collect()
    }

    #[test]
    fn key_spans_hold_the_entries_a_range_reads_in_either_direction() {
        use crate::ixkeys::KeyShape;
        use secantus_core::order::BinDataOrder;
        let values = [
            Bson::Null,
            Bson::Int32(3),
            Bson::Int64(5),
            Bson::Double(7.5),
            Bson::String("s".into()),
            Bson::Boolean(true),
        ];
        for dir in [1, -1] {
            let shape = KeyShape::new(&doc! {"a": dir}, None, BinDataOrder::Mongod);
            // `$gte 5`: the numbers from 5 up, and none of another type.
            let b = for_predicate(&Bson::Document(doc! {"$gte": 5}), false, dir == -1).unwrap();
            let spans = to_key_spans(&b, dir, &shape, 0).unwrap();
            assert_eq!(
                inside(&shape, &spans, &values),
                vec![Bson::Int64(5), Bson::Double(7.5)],
                "dir {dir}"
            );
            // `$lt 5`: the numbers below it.
            let b = for_predicate(&Bson::Document(doc! {"$lt": 5}), false, dir == -1).unwrap();
            let spans = to_key_spans(&b, dir, &shape, 0).unwrap();
            let got = inside(&shape, &spans, &values);
            // The end is inclusive (the caller re-checks it): 5 itself may be
            // read, nothing above it is.
            assert!(got.contains(&Bson::Int32(3)), "dir {dir}: {got:?}");
            assert!(!got.contains(&Bson::Double(7.5)), "dir {dir}: {got:?}");
            assert!(!got.contains(&Bson::String("s".into())), "dir {dir}");
            // An equality is its own key, whatever number type it is.
            let b = for_predicate(&Bson::Double(5.0), false, dir == -1).unwrap();
            let spans = to_key_spans(&b, dir, &shape, 0).unwrap();
            assert_eq!(inside(&shape, &spans, &values), vec![Bson::Int64(5)]);
            // A range over strings stays among them.
            let b = for_predicate(&Bson::Document(doc! {"$gt": "a"}), false, dir == -1).unwrap();
            let spans = to_key_spans(&b, dir, &shape, 0).unwrap();
            assert_eq!(
                inside(&shape, &spans, &values),
                vec![Bson::String("s".into())],
                "dir {dir}"
            );
        }
    }

    #[test]
    fn descending_spans_run_high_to_low() {
        let b = bounds(Bson::Document(doc! {"$in": [1, 3]}));
        let shape = crate::ixkeys::KeyShape::new(
            &doc! {"a": -1},
            None,
            secantus_core::order::BinDataOrder::Mongod,
        );
        let spans = to_key_spans(&b, -1, &shape, 0).unwrap();
        assert_eq!(spans.len(), 2);
        // The stored key of 3 (inverted) comes first.
        let three = shape.field_bytes(0, &Bson::Int32(3)).unwrap();
        assert_eq!(spans[0].lo, Some(three));
    }
}
