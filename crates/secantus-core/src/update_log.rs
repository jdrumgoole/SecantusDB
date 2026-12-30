//! What the log says about an update: the difference between the stored document and the new
//! one, when that is short enough, and what a change event reports of it.
//!
//! The comparison only borrows. It decides, innermost first, what is described and what is
//! written whole, and carries every size upwards, so each value is measured once. Values are
//! cloned at the end, when it is known what the result holds.

use std::borrow::Cow;

use bson::spec::BinarySubtype;
use bson::{Bson, Document};

/// How many documents and arrays inside one another are described part by part. Anything
/// deeper is compared and measured without recursion, and written whole if it changed.
const MAX_LEVELS: usize = 250;

/// How many bytes shorter than the new document a description must be to be logged.
const REQUIRED_SAVING: usize = 16;

/// The bytes of a document or array beside its elements: the length and the final zero.
const CONTAINER_BYTES: usize = 5;

/// What the engine knows about its own values that the `bson` crate does not.
pub trait Values {
    /// The size of this value's BSON payload when the engine stores in it something the `bson`
    /// crate has no value for (it looks like a document). `None`: an ordinary value.
    ///
    /// Such a value is never described in parts, whatever it looks like.
    fn payload_len(&self, _v: &Bson) -> Option<usize> {
        None
    }

    /// The bytes a field name stands for (the engine escapes names that are not UTF-8).
    ///
    /// Descriptions and events put escaped names behind a letter and join them with dots, so
    /// an escape has to mean the same bytes anywhere in a name.
    fn name_bytes<'a>(&self, name: &'a str) -> Cow<'a, [u8]> {
        Cow::Borrowed(name.as_bytes())
    }
}

/// Values without anything the `bson` crate does not know.
pub struct Plain;

impl Values for Plain {}

/// What to log for an update.
#[derive(Debug, Clone, PartialEq)]
pub enum Logged {
    /// Nothing changed: no entry.
    Nothing,
    /// The description, to be wrapped as `{$v: 2, diff: ..}`.
    Description(Document),
    /// The new document as it is, with the stored `_id` put in front if it has none.
    Whole,
}

/// How the change from `old` to `new` is logged.
pub fn how_logged(old: &Document, new: &Document, values: &impl Values) -> Logged {
    // The stored document keeps its `_id`, so emptying one with nothing else changes nothing.
    if new.is_empty() && old.len() == 1 && old.contains_key("_id") {
        return Logged::Nothing;
    }
    let (difference, new_size) = compare_documents(old, new, 1, values);
    match difference {
        None => Logged::Nothing,
        Some(d) if d.size + REQUIRED_SAVING <= new_size => Logged::Description(d.into_document()),
        Some(_) => Logged::Whole,
    }
}

/// The description of the change from `old` to `new`, whatever its size; empty when nothing
/// changed.
pub fn describe(old: &Document, new: &Document, values: &impl Values) -> Document {
    let (difference, _) = compare_documents(old, new, 1, values);
    difference.map_or_else(Document::new, Difference::into_document)
}

// ---------------------------------------------------------------------------------------------
// Comparing
// ---------------------------------------------------------------------------------------------

/// The difference between two documents or two arrays, borrowed from them.
struct Difference<'a> {
    /// The BSON size of the document this turns into.
    size: usize,
    parts: Parts<'a>,
}

enum Parts<'a> {
    Fields {
        dropped: Vec<&'a str>,
        changed: Vec<(&'a str, &'a Bson)>,
        added: Vec<(&'a str, &'a Bson)>,
        nested: Vec<(&'a str, Difference<'a>)>,
    },
    Items {
        shortened_to: Option<usize>,
        items: Vec<(usize, Item<'a>)>,
    },
}

enum Item<'a> {
    Written(&'a Bson),
    Nested(Difference<'a>),
}

/// What became of a value that has a counterpart in the old document.
enum Fate<'a> {
    Same,
    Written,
    Nested(Difference<'a>),
}

/// The difference (`None`: the same bytes) and the size of `new`.
fn compare_documents<'a>(
    old: &'a Document,
    new: &'a Document,
    level: usize,
    values: &impl Values,
) -> (Option<Difference<'a>>, usize) {
    let mut new_size = CONTAINER_BYTES;
    let mut early = Vec::new();
    let mut late = Vec::new();
    let mut changed = Vec::new();
    let mut added = Vec::new();
    let mut nested = Vec::new();
    // The sizes of the four kinds of part, each without its own header.
    let (mut dropped_size, mut changed_size, mut added_size, mut nested_size) = (0, 0, 0, 0);

    let mut rest = new.iter().peekable();
    for (name, old_value) in old {
        let Some(&(new_name, new_value)) = rest.peek() else {
            late.push(name.as_str());
            continue;
        };
        if name != new_name {
            early.push(name.as_str());
            continue;
        }
        rest.next();
        let (fate, value_size) = compare_values(old_value, new_value, level, values);
        let header = element_header(name, values);
        new_size += header + value_size;
        match fate {
            Fate::Same => {}
            Fate::Written => {
                changed_size += header + value_size;
                changed.push((name.as_str(), new_value));
            }
            Fate::Nested(difference) => {
                // One more for the letter in front of the name.
                nested_size += header + 1 + difference.size;
                nested.push((name.as_str(), difference));
            }
        }
    }
    for (name, value) in rest {
        added_size += element_header(name, values) + size_of(value, values);
        added.push((name.as_str(), value));
    }
    new_size += added_size;

    // A dropped field never matched, so if NEW has the name at all, it is among the added.
    early.retain(|name| !new.contains_key(name));
    late.retain(|name| !new.contains_key(name));
    if early.len() > 1 {
        early.sort_by_cached_key(|&name| values.name_bytes(name));
    }
    let mut dropped = late;
    dropped.append(&mut early);
    for name in &dropped {
        dropped_size += element_header(name, values) + 1;
    }

    if dropped.is_empty() && changed.is_empty() && added.is_empty() && nested.is_empty() {
        return (None, new_size);
    }
    let mut size = CONTAINER_BYTES + nested_size;
    for content in [dropped_size, changed_size, added_size] {
        if content > 0 {
            // A type, a one-letter name and its zero.
            size += 3 + CONTAINER_BYTES + content;
        }
    }
    let parts = Parts::Fields {
        dropped,
        changed,
        added,
        nested,
    };
    (Some(Difference { size, parts }), new_size)
}

/// As [`compare_documents`], position by position.
fn compare_arrays<'a>(
    old: &'a [Bson],
    new: &'a [Bson],
    level: usize,
    values: &impl Values,
) -> (Option<Difference<'a>>, usize) {
    let mut new_size = CONTAINER_BYTES;
    // The mark that this describes an array: type, `a`, zero, true.
    let mut size = CONTAINER_BYTES + 4;
    let mut items = Vec::new();
    let shortened_to = (new.len() < old.len()).then_some(new.len());
    if shortened_to.is_some() {
        size += 3 + 4;
    }
    for (position, new_value) in new.iter().enumerate() {
        let (fate, value_size) = match old.get(position) {
            Some(old_value) => compare_values(old_value, new_value, level, values),
            None => (Fate::Written, size_of(new_value, values)),
        };
        let header = 2 + digits(position);
        new_size += header + value_size;
        match fate {
            Fate::Same => {}
            Fate::Written => {
                size += header + 1 + value_size;
                items.push((position, Item::Written(new_value)));
            }
            Fate::Nested(difference) => {
                size += header + 1 + difference.size;
                items.push((position, Item::Nested(difference)));
            }
        }
    }
    if shortened_to.is_none() && items.is_empty() {
        return (None, new_size);
    }
    let parts = Parts::Items {
        shortened_to,
        items,
    };
    (Some(Difference { size, parts }), new_size)
}

/// What to say of `new` in the place of `old`, and the payload size of `new`. `level` is that
/// of the container they are in.
fn compare_values<'a>(
    old: &'a Bson,
    new: &'a Bson,
    level: usize,
    values: &impl Values,
) -> (Fate<'a>, usize) {
    if level < MAX_LEVELS {
        let compared = match (old, new) {
            (Bson::Document(a), Bson::Document(b)) if both_ordinary(old, new, values) => {
                Some(compare_documents(a, b, level + 1, values))
            }
            (Bson::Array(a), Bson::Array(b)) if both_ordinary(old, new, values) => {
                Some(compare_arrays(a, b, level + 1, values))
            }
            _ => None,
        };
        if let Some((difference, size)) = compared {
            let fate = match difference {
                None => Fate::Same,
                Some(d) if d.size < size => Fate::Nested(d),
                Some(_) => Fate::Written,
            };
            return (fate, size);
        }
    }
    let fate = if same_bytes(old, new) {
        Fate::Same
    } else {
        Fate::Written
    };
    (fate, size_of(new, values))
}

fn both_ordinary(old: &Bson, new: &Bson, values: &impl Values) -> bool {
    values.payload_len(old).is_none() && values.payload_len(new).is_none()
}

impl Difference<'_> {
    fn into_document(self) -> Document {
        let mut out = Document::new();
        match self.parts {
            Parts::Fields {
                dropped,
                changed,
                added,
                nested,
            } => {
                if !dropped.is_empty() {
                    let names = dropped
                        .into_iter()
                        .map(|name| (name.to_owned(), false.into()));
                    out.insert("d", names.collect::<Document>());
                }
                for (part, fields) in [("u", changed), ("i", added)] {
                    if !fields.is_empty() {
                        let fields = fields.into_iter().map(|(n, v)| (n.to_owned(), v.clone()));
                        out.insert(part, fields.collect::<Document>());
                    }
                }
                for (name, difference) in nested {
                    out.insert(format!("s{name}"), difference.into_document());
                }
            }
            Parts::Items {
                shortened_to,
                items,
            } => {
                out.insert("a", true);
                if let Some(length) = shortened_to {
                    // An array that fits in a BSON document has fewer items than an i32 counts.
                    out.insert("l", i32::try_from(length).unwrap_or(i32::MAX));
                }
                for (position, item) in items {
                    match item {
                        Item::Written(value) => out.insert(format!("u{position}"), value.clone()),
                        Item::Nested(difference) => {
                            out.insert(format!("s{position}"), difference.into_document())
                        }
                    };
                }
            }
        }
        out
    }
}

// ---------------------------------------------------------------------------------------------
// Sameness and size, without recursion: these also serve what is nested too deep to describe
// ---------------------------------------------------------------------------------------------

/// Whether two values would have the same bytes.
fn same_bytes(a: &Bson, b: &Bson) -> bool {
    let mut open = Vec::new();
    if !same_outside(a, b, &mut open) {
        return false;
    }
    while let Some(pair) = open.pop() {
        let same = match pair {
            (Container::Fields(a), Container::Fields(b)) => {
                a.len() == b.len()
                    && a.iter()
                        .zip(b)
                        .all(|((n, v), (m, w))| n == m && same_outside(v, w, &mut open))
            }
            (Container::Items(a), Container::Items(b)) => {
                a.len() == b.len() && a.iter().zip(b).all(|(v, w)| same_outside(v, w, &mut open))
            }
            _ => false,
        };
        if !same {
            return false;
        }
    }
    true
}

#[derive(Clone, Copy)]
enum Container<'a> {
    Fields(&'a Document),
    Items(&'a [Bson]),
}

/// Compares all but what is inside containers, which are left in `open`.
fn same_outside<'a>(
    a: &'a Bson,
    b: &'a Bson,
    open: &mut Vec<(Container<'a>, Container<'a>)>,
) -> bool {
    match (a, b) {
        (Bson::Document(a), Bson::Document(b)) => {
            open.push((Container::Fields(a), Container::Fields(b)));
            true
        }
        (Bson::Array(a), Bson::Array(b)) => {
            open.push((Container::Items(a), Container::Items(b)));
            true
        }
        (Bson::JavaScriptCodeWithScope(a), Bson::JavaScriptCodeWithScope(b)) => {
            open.push((Container::Fields(&a.scope), Container::Fields(&b.scope)));
            a.code == b.code
        }
        // Equal numbers can have different bytes, and a NaN is not even equal to itself.
        (Bson::Double(a), Bson::Double(b)) => a.to_bits() == b.to_bits(),
        (Bson::Decimal128(a), Bson::Decimal128(b)) => a.bytes() == b.bytes(),
        // One subtype byte can be spelled as two variants.
        (Bson::Binary(a), Bson::Binary(b)) => {
            u8::from(a.subtype) == u8::from(b.subtype) && a.bytes == b.bytes
        }
        _ => a == b,
    }
}

/// The size of a value's payload: without its type and its name.
fn size_of(value: &Bson, values: &impl Values) -> usize {
    let mut open = Vec::new();
    let mut size = size_outside(value, values, &mut open);
    while let Some(container) = open.pop() {
        match container {
            Container::Fields(fields) => {
                for (name, value) in fields {
                    size += element_header(name, values) + size_outside(value, values, &mut open);
                }
            }
            Container::Items(items) => {
                for (position, value) in items.iter().enumerate() {
                    size += 2 + digits(position) + size_outside(value, values, &mut open);
                }
            }
        }
    }
    size
}

/// The size of all but the elements of containers, which are left in `open`.
fn size_outside<'a>(value: &'a Bson, values: &impl Values, open: &mut Vec<Container<'a>>) -> usize {
    if let Some(size) = values.payload_len(value) {
        return size;
    }
    // A string has its length in front and a zero behind.
    let string = |text: &str| 4 + text.len() + 1;
    match value {
        Bson::Document(fields) => {
            open.push(Container::Fields(fields));
            CONTAINER_BYTES
        }
        Bson::Array(items) => {
            open.push(Container::Items(items));
            CONTAINER_BYTES
        }
        Bson::JavaScriptCodeWithScope(js) => {
            open.push(Container::Fields(&js.scope));
            4 + string(&js.code) + CONTAINER_BYTES
        }
        Bson::Null | Bson::Undefined | Bson::MinKey | Bson::MaxKey => 0,
        Bson::Boolean(_) => 1,
        Bson::Int32(_) => 4,
        Bson::Double(_) | Bson::Int64(_) | Bson::Timestamp(_) | Bson::DateTime(_) => 8,
        Bson::ObjectId(_) => 12,
        Bson::Decimal128(_) => 16,
        Bson::String(text) | Bson::Symbol(text) | Bson::JavaScriptCode(text) => string(text),
        Bson::RegularExpression(regex) => regex.pattern.len() + 1 + regex.options.len() + 1,
        Bson::Binary(binary) => {
            // The old binary subtype repeats the length inside.
            let inner = match binary.subtype {
                BinarySubtype::BinaryOld => 4,
                _ => 0,
            };
            4 + 1 + inner + binary.bytes.len()
        }
        Bson::DbPointer(_) => string(&pointer_namespace(value)) + 12,
    }
}

/// The crate keeps the parts of a (long deprecated) pointer to itself, except in Extended JSON.
fn pointer_namespace(pointer: &Bson) -> String {
    let json = pointer.clone().into_canonical_extjson();
    json.get("$dbPointer")
        .and_then(|inside| inside.get("$ref"))
        .and_then(|namespace| namespace.as_str())
        .unwrap_or_default()
        .to_owned()
}

/// The size of an element's type and name.
fn element_header(name: &str, values: &impl Values) -> usize {
    1 + values.name_bytes(name).len() + 1
}

/// The length of an array position written as a name.
fn digits(position: usize) -> usize {
    position.checked_ilog10().map_or(1, |log| log as usize + 1)
}

// ---------------------------------------------------------------------------------------------
// Change events
// ---------------------------------------------------------------------------------------------

/// What a change event says of a description: `{updatedFields, removedFields, truncatedArrays,
/// disambiguatedPaths}`. `None` if `d` is not a description that [`describe`] could have made.
///
/// Different paths can have the same text (`a.b` as one name, or `b` inside `a`), but a
/// `Document` holds a name once. The later value then takes the place of the earlier one, as
/// for any reader that puts the fields of the event in a map. `removedFields` and
/// `truncatedArrays` are arrays and keep both.
pub fn event_fields(d: &Document) -> Option<Document> {
    let mut event = Event::default();
    event.read_fields(d, 1)?;
    let mut out = Document::new();
    out.insert("updatedFields", event.updated);
    out.insert("removedFields", event.removed);
    out.insert("truncatedArrays", event.truncated);
    out.insert("disambiguatedPaths", event.disambiguated);
    Some(out)
}

#[derive(Default)]
struct Event<'a> {
    updated: Document,
    removed: Vec<Bson>,
    truncated: Vec<Bson>,
    disambiguated: Document,
    /// Where the reading is.
    path: Vec<Step<'a>>,
}

#[derive(Clone, Copy)]
enum Step<'a> {
    Name(&'a str),
    Position(i32),
}

impl<'a> Event<'a> {
    fn read_fields(&mut self, d: &'a Document, level: usize) -> Option<()> {
        // An event reports removals after the values, so the parts are found first.
        let (mut dropped, mut changed, mut added) = (None, None, None);
        let mut nested = Vec::new();
        for (part, content) in d {
            let content = content.as_document()?;
            let later_found = !nested.is_empty();
            match part.as_str() {
                "d" if changed.is_none() && added.is_none() && !later_found => {
                    dropped = Some(content);
                }
                "u" if added.is_none() && !later_found => changed = Some(content),
                "i" if !later_found => added = Some(content),
                _ => nested.push((part.strip_prefix('s')?, content)),
            }
        }
        for (name, value) in [changed, added].into_iter().flatten().flatten() {
            self.at(Step::Name(name), |event| event.update(value));
        }
        for name in dropped.into_iter().flat_map(Document::keys) {
            self.at(Step::Name(name), |event| {
                let path = event.path_text();
                event.removed.push(path.into());
            });
        }
        for (name, content) in nested {
            self.at(Step::Name(name), |event| event.read_nested(content, level))?;
        }
        Some(())
    }

    fn read_items(&mut self, d: &'a Document, level: usize) -> Option<()> {
        for (index, (part, content)) in d.iter().enumerate() {
            match (index, part.as_str()) {
                (0, _) => {
                    // The caller has seen the name.
                    if content != &Bson::Boolean(true) {
                        return None;
                    }
                }
                (1, "l") => {
                    let length = content.as_i32()?;
                    let mut entry = Document::new();
                    entry.insert("field", self.path_text());
                    entry.insert("newSize", length);
                    self.truncated.push(entry.into());
                }
                _ => {
                    if let Some(position) = part.strip_prefix('u') {
                        self.at(position_step(position)?, |event| event.update(content));
                    } else {
                        let step = position_step(part.strip_prefix('s')?)?;
                        let content = content.as_document()?;
                        self.at(step, |event| event.read_nested(content, level))?;
                    }
                }
            }
        }
        Some(())
    }

    fn read_nested(&mut self, d: &'a Document, level: usize) -> Option<()> {
        if level >= MAX_LEVELS {
            return None;
        }
        // Nothing would have been logged for a value that did not change.
        let (first, _) = d.iter().next()?;
        if first == "a" {
            self.read_items(d, level + 1)
        } else {
            self.read_fields(d, level + 1)
        }
    }

    fn at<T>(&mut self, step: Step<'a>, read: impl FnOnce(&mut Self) -> T) -> T {
        self.path.push(step);
        let result = read(self);
        self.path.pop();
        result
    }

    fn update(&mut self, value: &Bson) {
        let path = self.path_text();
        self.updated.insert(path, value.clone());
    }

    /// The path joined by dots; its parts are recorded too if the text does not tell them.
    fn path_text(&mut self) -> String {
        let mut text = String::new();
        let mut unclear = false;
        for (index, step) in self.path.iter().enumerate() {
            if index > 0 {
                text.push('.');
            }
            match step {
                Step::Name(name) => {
                    unclear |= name.contains('.') || (index > 0 && reads_as_position(name));
                    text.push_str(name);
                }
                Step::Position(position) => text.push_str(&position.to_string()),
            }
        }
        if unclear {
            let steps = self.path.iter().map(|step| match *step {
                Step::Name(name) => Bson::from(name),
                Step::Position(position) => Bson::from(position),
            });
            let steps: Vec<Bson> = steps.collect();
            self.disambiguated.insert(text.as_str(), steps);
        }
        text
    }
}

/// Whether a field name looks just as an array position would.
fn reads_as_position(name: &str) -> bool {
    name == "0" || (all_digits(name) && !name.starts_with('0'))
}

fn position_step<'a>(text: &str) -> Option<Step<'a>> {
    // `parse` alone would take a sign.
    let position = all_digits(text).then(|| text.parse().ok())??;
    Some(Step::Position(position))
}

fn all_digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit())
}

#[cfg(test)]
mod tests;
