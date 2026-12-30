//! The keys a document gives an index on a list of dotted paths, and when it is refused.
//!
//! All paths are walked together. A path goes down through documents until it finishes or meets an
//! array; the paths that met one must have met the same one, and then go through it in rounds, one
//! round per element. What a round leads to is handled the same way, one level further in.

use std::collections::BTreeSet;
use std::fmt::Write;

use bson::spec::BinarySubtype;
use bson::{Bson, Document};

/// Arrays entered one inside the other, and values printed one inside the other. No stored
/// document nests this deep, so the limit only protects the stack.
const DEEPEST: usize = 250;

static MISSING: Bson = Bson::Null;
static EMPTY: Bson = Bson::Undefined;

#[derive(Debug)]
pub struct Keys<'a> {
    /// One value per path in each key, in the order made; repeats allowed. The null of a missing
    /// value and the undefined of an empty array are `'static` values.
    pub keys: Vec<Vec<&'a Bson>>,
    /// For each path, the parts (by index in the path) at which it spreads.
    pub spread: Vec<BTreeSet<usize>>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Refusal<'a> {
    /// Two paths met different arrays: the last part each consumed. `first` belongs to the path
    /// that came first, `second` to the one that disagreed with it.
    TwoArrays { second: &'a str, first: &'a str },
    /// `part` is a position in `array` and also a field of one of its elements.
    Ambiguous { part: &'a str, array: &'a [Bson] },
}

/// Where a path stands.
#[derive(Clone, Copy)]
enum At<'a> {
    /// Finished. `found` is false for the null that stands for a missing value.
    Done { value: &'a Bson, found: bool },
    /// Stopped at an array. `whole` is the same array as a value; its address is its identity.
    Array {
        whole: &'a Bson,
        items: &'a [Bson],
        by_position: bool,
    },
    /// In an array, on the element at the position `name`, whatever the round.
    Held { item: &'a Bson, name: &'a str },
    /// In an array, on the element of the round.
    Spread,
}

#[derive(Clone, Copy)]
struct Place<'a> {
    at: At<'a>,
    /// The parts not consumed yet.
    rest: Option<&'a str>,
    /// The part consumed last, and how many have been.
    last: &'a str,
    consumed: usize,
}

const NOT_FOUND: At<'static> = At::Done {
    value: &MISSING,
    found: false,
};

fn split_part(path: &str) -> (&str, Option<&str>) {
    match path.split_once('.') {
        Some((part, rest)) => (part, Some(rest)),
        None => (path, None),
    }
}

impl<'a> Place<'a> {
    fn start(doc: &'a Document, path: &'a str) -> Self {
        Self::down(doc, path, 0)
    }

    /// Follows field names from `doc` until the path finishes or meets an array.
    fn down(mut doc: &'a Document, mut path: &'a str, mut consumed: usize) -> Self {
        loop {
            let (last, rest) = split_part(path);
            consumed += 1;
            let at = match (doc.get(last), rest) {
                (Some(whole @ Bson::Array(items)), _) => At::Array {
                    whole,
                    items,
                    by_position: false,
                },
                (Some(value), None) => At::Done { value, found: true },
                (Some(Bson::Document(inner)), Some(more)) => {
                    doc = inner;
                    path = more;
                    continue;
                }
                _ => NOT_FOUND,
            };
            return Place {
                at,
                rest,
                last,
                consumed,
            };
        }
    }

    /// Goes on from the array element `item`, which was chosen by a position if `by_position`.
    fn onto_element(self, item: &'a Bson, by_position: bool) -> Self {
        let at = match (item, self.rest) {
            // Only a position leads into an array that is directly inside an array.
            (Bson::Array(items), _) if by_position => At::Array {
                whole: item,
                items,
                by_position,
            },
            (_, None) => At::Done {
                value: item,
                found: true,
            },
            (Bson::Document(doc), Some(rest)) => return Self::down(doc, rest, self.consumed),
            _ => NOT_FOUND,
        };
        Place { at, ..self }
    }

    /// Decides what a path that met an array does there. Returns whether it counts as spreading.
    fn settle(&mut self) -> bool {
        let At::Array {
            whole,
            items,
            by_position,
        } = self.at
        else {
            return false;
        };
        if let Some(rest) = self.rest {
            let (name, after) = split_part(rest);
            if let Some(item) = position(name).and_then(|index| items.get(index)) {
                self.at = At::Held { item, name };
                self.rest = after;
                self.last = name;
                self.consumed += 1;
                return false;
            }
        }
        let ended = self.rest.is_none();
        if items.is_empty() {
            self.at = if ended {
                At::Done {
                    value: &EMPTY,
                    found: true,
                }
            } else {
                NOT_FOUND
            };
            return !by_position;
        }
        if ended && by_position {
            self.at = At::Done {
                value: whole,
                found: true,
            };
            return false;
        }
        self.at = At::Spread;
        true
    }
}

/// The position a part can stand for. `00`, `01`, `+1` and huge numbers are only names.
fn position(part: &str) -> Option<usize> {
    let bytes = part.as_bytes();
    let plain = bytes == b"0"
        || (bytes.first().is_some_and(|b| *b != b'0') && bytes.iter().all(u8::is_ascii_digit));
    if plain {
        part.parse().ok()
    } else {
        None
    }
}

fn has_position(path: &str) -> bool {
    path.split('.').any(|part| position(part).is_some())
}

/// The array the paths are stopped at, set by the first of them.
#[derive(Default)]
struct Meeting<'a>(Option<(&'a Bson, &'a str)>);

impl<'a> Meeting<'a> {
    fn join(&mut self, place: &Place<'a>) -> Result<(), Refusal<'a>> {
        let At::Array { whole, .. } = place.at else {
            return Ok(());
        };
        match self.0 {
            None => self.0 = Some((whole, place.last)),
            // Equal arrays in two places are two arrays, so addresses are compared.
            Some((array, first)) if !std::ptr::eq(array, whole) => {
                return Err(Refusal::TwoArrays {
                    second: place.last,
                    first,
                });
            }
            Some(_) => {}
        }
        Ok(())
    }
}

fn check_name<'a>(item: &Bson, name: &'a str, array: &'a [Bson]) -> Result<(), Refusal<'a>> {
    match item {
        Bson::Document(doc) if doc.contains_key(name) => {
            Err(Refusal::Ambiguous { part: name, array })
        }
        _ => Ok(()),
    }
}

/// With `KEYS` it makes keys. Without, it only looks for a refusal: `places` then holds just the
/// paths that can still take part in one, and arrays that cannot lead to one are not gone through.
struct Walk<'a, const KEYS: bool> {
    /// A stack: each level puts the places of its current round on top.
    places: Vec<Place<'a>>,
    sparse: bool,
    made: Keys<'a>,
}

impl<'a, const KEYS: bool> Walk<'a, KEYS> {
    fn push(&mut self, place: Place<'a>) {
        // A path stopped at its end, or finished, meets no further array.
        if KEYS || (place.rest.is_some() && matches!(place.at, At::Array { .. })) {
            self.places.push(place);
        }
    }

    /// Goes on with the places from `base` up, of which some are stopped at `met`.
    fn go_on(&mut self, base: usize, met: Meeting<'a>, level: usize) -> Result<(), Refusal<'a>> {
        let Some((Bson::Array(items), _)) = met.0 else {
            self.make_key(base);
            return Ok(());
        };
        let places = &mut self.places[base..];
        if !KEYS {
            let numbered = || places.iter().any(|p| p.rest.is_some_and(has_position));
            if places.is_empty() || (places.len() == 1 && !numbered()) {
                return Ok(());
            }
        }
        if level > DEEPEST {
            // The whole array as the value keeps everything that is in it.
            for place in places {
                if let At::Array { whole, .. } = place.at {
                    place.at = At::Done {
                        value: whole,
                        found: true,
                    };
                }
            }
            self.make_key(base);
            return Ok(());
        }

        let (mut held, mut spreads) = (false, false);
        for (path, place) in places.iter_mut().enumerate() {
            if place.settle() && KEYS {
                self.made.spread[path].insert(place.consumed - 1);
            }
            held |= matches!(place.at, At::Held { .. });
            spreads |= matches!(place.at, At::Spread);
        }
        if !held && !spreads {
            self.make_key(base);
            return Ok(());
        }
        if spreads {
            if KEYS && level == 0 {
                self.made.keys.reserve(items.len());
            }
            for item in items {
                self.round(base, items, item, level)?;
            }
            return Ok(());
        }
        // Every round would be the same, so one is enough, but for the names in the elements.
        self.round(base, items, &items[0], level)?;
        for item in &items[1..] {
            for place in &self.places[base..] {
                if let At::Held { name, .. } = place.at {
                    check_name(item, name, items)?;
                }
            }
        }
        Ok(())
    }

    fn round(
        &mut self,
        base: usize,
        items: &'a [Bson],
        item: &'a Bson,
        level: usize,
    ) -> Result<(), Refusal<'a>> {
        let top = self.places.len();
        let mut met = Meeting::default();
        for index in base..top {
            let mut place = self.places[index];
            match place.at {
                At::Held { item: own, name } => {
                    check_name(item, name, items)?;
                    place = place.onto_element(own, true);
                }
                At::Spread => place = place.onto_element(item, false),
                At::Done { .. } | At::Array { .. } => {}
            }
            met.join(&place)?;
            self.push(place);
        }
        self.go_on(top, met, level + 1)?;
        self.places.truncate(top);
        Ok(())
    }

    fn make_key(&mut self, base: usize) {
        if !KEYS {
            return;
        }
        let mut any_found = false;
        let mut key = Vec::with_capacity(self.places.len() - base);
        for place in &self.places[base..] {
            if let At::Done { value, found } = place.at {
                any_found |= found;
                key.push(value);
            }
        }
        if any_found || !self.sparse {
            self.made.keys.push(key);
        }
    }
}

pub fn keys<'a>(
    doc: &'a Document,
    paths: &[&'a str],
    sparse: bool,
) -> Result<Keys<'a>, Refusal<'a>> {
    let mut made = Keys {
        keys: Vec::new(),
        spread: vec![BTreeSet::new(); paths.len()],
    };
    // Most documents finish every path here, with nothing allocated but the key.
    let mut key = Vec::with_capacity(paths.len());
    let mut any_found = false;
    for (index, path) in paths.iter().enumerate() {
        let place = Place::start(doc, path);
        if let At::Done { value, found } = place.at {
            any_found |= found;
            key.push(value);
            continue;
        }
        let mut walk = Walk::<true> {
            places: Vec::with_capacity(paths.len() * 3),
            sparse,
            made,
        };
        let mut met = Meeting::default();
        let before = paths[..index].iter().map(|path| Place::start(doc, path));
        let after = paths[index + 1..].iter().map(|p| Place::start(doc, p));
        for place in before.chain([place]).chain(after) {
            met.join(&place)?;
            walk.push(place);
        }
        walk.go_on(0, met, 0)?;
        return Ok(walk.made);
    }
    if any_found || !sparse {
        made.keys.push(key);
    }
    Ok(made)
}

/// The refusal alone, making no keys.
pub fn refusal<'a>(doc: &'a Document, paths: &[&'a str]) -> Option<Refusal<'a>> {
    // One path cannot meet two arrays, and without a number nothing is ambiguous.
    if paths.len() < 2 && !paths.iter().any(|path| has_position(path)) {
        return None;
    }
    let mut walk = Walk::<false> {
        places: Vec::new(),
        sparse: false,
        made: Keys {
            keys: Vec::new(),
            spread: Vec::new(),
        },
    };
    let mut met = Meeting::default();
    for path in paths {
        let place = Place::start(doc, path);
        if let Err(refusal) = met.join(&place) {
            return Some(refusal);
        }
        walk.push(place);
    }
    walk.go_on(0, met, 0).err()
}

/// How many of the paths are stopped at an array when walked alone, going down by field names.
pub fn arrays_met(doc: &Document, paths: &[&str]) -> usize {
    paths
        .iter()
        .filter(|path| matches!(Place::start(doc, path).at, At::Array { .. }))
        .count()
}

impl Refusal<'_> {
    /// The message for an index. `print` may print a value itself (the engine has values that look
    /// like documents).
    pub fn index_message(&self, print: &dyn Fn(&Bson) -> Option<String>) -> String {
        match self {
            Refusal::TwoArrays { second, first } => {
                format!("cannot index parallel arrays [{second}] [{first}]")
            }
            Refusal::Ambiguous { part, array } => ambiguous_message(part, array, print),
        }
    }
}

/// The message for a number that is both a position in `array` and a field of an element.
pub fn ambiguous_message(
    part: &str,
    array: &[Bson],
    print: &dyn Fn(&Bson) -> Option<String>,
) -> String {
    const LONGEST: usize = 1024;
    const KEPT: usize = 341;
    let mut printer = Printer {
        out: String::new(),
        print,
    };
    let entries = array.iter().enumerate().map(|(i, v)| (Some(i), v));
    printer.entries(('{', '}'), entries, 0);
    let mut text = printer.out;
    if text.len() >= LONGEST {
        let tail = &text[char_start(&text, text.len() - KEPT)..];
        text = format!("{} .......... {tail}", &text[..char_start(&text, KEPT)]);
    }
    format!(
        "Ambiguous field name found in array (do not use numeric field names in embedded \
         elements in an array), field: '{part}' for array: {text}"
    )
}

/// The start of the character that the byte `at` is in.
fn char_start(text: &str, mut at: usize) -> usize {
    while !text.is_char_boundary(at) {
        at -= 1;
    }
    at
}

struct Printer<'p> {
    out: String,
    print: &'p dyn Fn(&Bson) -> Option<String>,
}

impl Printer<'_> {
    fn entries<'v, N: std::fmt::Display>(
        &mut self,
        (open, close): (char, char),
        entries: impl Iterator<Item = (Option<N>, &'v Bson)>,
        level: usize,
    ) {
        self.out.push(open);
        let mut before = " ";
        for (name, value) in entries {
            self.out.push_str(before);
            before = ", ";
            if let Some(name) = name {
                self.put(format_args!("{name}: "));
            }
            self.value(value, level + 1);
        }
        if before != " " {
            self.out.push(' ');
        }
        self.out.push(close);
    }

    fn value(&mut self, value: &Bson, level: usize) {
        if let Some(text) = (self.print)(value) {
            self.out.push_str(&text);
            return;
        }
        match value {
            Bson::Document(_) | Bson::Array(_) if level > DEEPEST => self.out.push_str("..."),
            Bson::Document(doc) => {
                self.entries(('{', '}'), doc.iter().map(|(k, v)| (Some(k), v)), level);
            }
            Bson::Array(items) => {
                let unnamed = items.iter().map(|v| (None::<&str>, v));
                self.entries(('[', ']'), unnamed, level);
            }
            // Apart, so that nested values do not pay for its stack frame.
            _ => self.scalar(value),
        }
    }

    #[inline(never)]
    fn scalar(&mut self, value: &Bson) {
        match value {
            Bson::Double(v) => self.double(*v),
            Bson::String(v) => self.string(v),
            Bson::Boolean(v) => self.put(format_args!("{v}")),
            Bson::Null => self.out.push_str("null"),
            Bson::Undefined => self.out.push_str("undefined"),
            Bson::MinKey => self.out.push_str("MinKey"),
            Bson::MaxKey => self.out.push_str("MaxKey"),
            Bson::Int32(v) => self.put(format_args!("{v}")),
            Bson::Int64(v) => self.put(format_args!("{v}")),
            Bson::Decimal128(v) => self.put(format_args!("{v}")),
            Bson::ObjectId(v) => self.put(format_args!("ObjectId('{v}')")),
            Bson::DateTime(v) => self.put(format_args!("new Date({})", v.timestamp_millis())),
            Bson::Timestamp(v) => {
                self.put(format_args!("Timestamp({}, {})", v.time, v.increment));
            }
            Bson::RegularExpression(v) => self.put(format_args!("/{}/{}", v.pattern, v.options)),
            Bson::Binary(v) => self.binary(v),
            Bson::Symbol(v) => self.string(v),
            Bson::JavaScriptCode(v) => self.out.push_str(v),
            Bson::JavaScriptCodeWithScope(v) => {
                self.put(format_args!("CodeWScope( {}, ", v.code));
                let scope = v.scope.iter().map(|(k, v)| (Some(k), v));
                self.entries(('{', '}'), scope, DEEPEST);
                self.out.push(')');
            }
            // A DBPointer or a container, neither of which gets here as itself.
            other => self.put(format_args!("{other}")),
        }
    }

    fn put(&mut self, text: std::fmt::Arguments<'_>) {
        // Writing to a `String` cannot fail.
        let _ = self.out.write_fmt(text);
    }

    fn string(&mut self, text: &str) {
        const LONGEST: usize = 160;
        const KEPT: usize = 150;
        self.out.push('"');
        if text.len() >= LONGEST {
            self.out.push_str(&text[..char_start(text, KEPT)]);
            self.out.push_str("...");
        } else {
            self.out.push_str(text);
        }
        self.out.push('"');
    }

    fn double(&mut self, value: f64) {
        let size = value.abs();
        if value.is_nan() {
            self.out.push_str("nan");
        } else if value.is_infinite() {
            self.out.push_str(if value > 0.0 { "inf" } else { "-inf" });
        } else if size != 0.0 && !(1e-4..1e16).contains(&size) {
            // Rust writes `1e-5` and `1e16`; the exponent wanted has a sign and two digits.
            let text = format!("{value:e}");
            let (digits, exponent) = text.split_once('e').unwrap_or((&text, "0"));
            let (sign, exponent) = match exponent.strip_prefix('-') {
                Some(exponent) => ('-', exponent),
                None => ('+', exponent),
            };
            self.put(format_args!("{digits}e{sign}{exponent:0>2}"));
        } else {
            self.put(format_args!("{value}"));
            if value.fract() == 0.0 {
                self.out.push_str(".0");
            }
        }
    }

    fn binary(&mut self, value: &bson::Binary) {
        let uuid = value.subtype == BinarySubtype::Uuid && value.bytes.len() == 16;
        if uuid {
            self.out.push_str("UUID(\"");
        } else {
            self.put(format_args!("BinData({}, ", u8::from(value.subtype)));
        }
        for (index, byte) in value.bytes.iter().enumerate() {
            if uuid && matches!(index, 4 | 6 | 8 | 10) {
                self.out.push('-');
            }
            if uuid {
                self.put(format_args!("{byte:02x}"));
            } else {
                self.put(format_args!("{byte:02X}"));
            }
        }
        self.out.push_str(if uuid { "\")" } else { ")" });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bson::{bson, doc};

    fn plain(_: &Bson) -> Option<String> {
        None
    }

    fn made(doc: Document, paths: &[&str], sparse: bool) -> Vec<Bson> {
        let made = keys(&doc, paths, sparse).unwrap();
        assert_eq!(refusal(&doc, paths), None);
        let owned = |key: Vec<&Bson>| Bson::Array(key.into_iter().cloned().collect());
        made.keys.into_iter().map(owned).collect()
    }

    fn spread(doc: Document, path: &str) -> Vec<usize> {
        let made = keys(&doc, &[path], false).unwrap();
        made.spread[0].iter().copied().collect()
    }

    fn refused(doc: Document, paths: &[&str]) -> String {
        let refused = keys(&doc, paths, false).unwrap_err();
        assert_eq!(refusal(&doc, paths), Some(refused));
        refused.index_message(&plain)
    }

    fn printed(value: impl Into<Bson>) -> String {
        let text = ambiguous_message("0", &[value.into()], &plain);
        let (_, array) = text.split_once("for array: { 0: ").unwrap();
        array.strip_suffix(" }").unwrap().to_owned()
    }

    #[test]
    fn documents_without_arrays() {
        let doc = doc! { "a": { "b": 1, "0": 2 }, "x.y": 3 };
        let paths = ["a.b", "a.0", "a.c", "a.b.c", "x.y"];
        assert_eq!(made(doc, &paths, false), [bson!([1, 2, null, null, null])]);
    }

    #[test]
    fn elements_in_rounds() {
        let doc = doc! { "a": [{ "b": 1, "c": 2 }, { "b": 3 }, { "c": [4, 5] }] };
        assert_eq!(
            made(doc, &["a.b", "a.c"], false),
            [
                bson!([1, 2]),
                bson!([3, null]),
                bson!([null, 4]),
                bson!([null, 5])
            ]
        );
        // An array directly inside an array is a value, and is not entered.
        let nested = doc! { "a": [[{ "b": 1 }]] };
        assert_eq!(made(nested.clone(), &["a.b"], false), [bson!([null])]);
        assert_eq!(made(nested, &["a"], false), [bson!([[{ "b": 1 }]])]);
    }

    #[test]
    fn positions() {
        let doc = doc! { "a": [1, 2] };
        assert_eq!(made(doc.clone(), &["a.1"], false), [bson!([2])]);
        assert_eq!(
            made(doc.clone(), &["a", "a.0"], false),
            [bson!([1, 1]), bson!([2, 1])]
        );
        for name in ["01", "00", "+1", "-1", "2", "99999999999999999999999", ""] {
            let path = format!("a.{name}");
            assert_eq!(made(doc.clone(), &[&path], true), [] as [Bson; 0], "{name}");
        }
        let whole = doc! { "a": [[1, 2]] };
        assert_eq!(made(whole, &["a.0"], false), [bson!([[1, 2]])]);
    }

    #[test]
    fn empty_arrays_and_sparse() {
        let empty = doc! { "a": [] };
        let undefined = [Bson::Array(vec![Bson::Undefined])];
        assert_eq!(made(empty.clone(), &["a"], true), undefined);
        assert_eq!(made(doc! { "a": [[]] }, &["a.0"], true), undefined);
        assert_eq!(made(empty.clone(), &["a.b"], false), [bson!([null])]);
        assert_eq!(made(empty, &["a.b"], true), []);
        let some = doc! { "a": [{ "b": 1 }, 2, { "b": null }] };
        assert_eq!(made(some, &["a.b"], true), [bson!([1]), bson!([null])]);
    }

    #[test]
    fn where_a_path_spreads() {
        assert_eq!(spread(doc! { "a": [{ "b": [1] }] }, "a.b"), [0, 1]);
        assert_eq!(spread(doc! { "a": [1] }, "a.0"), [0; 0]);
        assert_eq!(spread(doc! { "a": [1, { "b": [1] }] }, "a.1.b"), [2]);
        assert_eq!(spread(doc! { "a": [] }, "a.b"), [0]);
        assert_eq!(spread(doc! { "a": [[]] }, "a.0.b"), [0; 0]);
        assert_eq!(spread(doc! { "a": [[1]] }, "a.0.b"), [1]);
    }

    #[test]
    fn two_arrays() {
        let doc = doc! { "a": [1], "b": [1], "c": { "d": [] } };
        assert_eq!(
            refused(doc.clone(), &["a", "b"]),
            "cannot index parallel arrays [b] [a]"
        );
        assert_eq!(
            refused(doc, &["c.d", "a.0"]),
            "cannot index parallel arrays [a] [d]"
        );
        // Not one array, though the elements are equal; and one array reached in two ways.
        let twice = doc! { "a": [{ "b": [1, 2] }, { "b": [1, 2] }] };
        assert_eq!(
            refused(twice, &["a.0.b", "a.b"]),
            "cannot index parallel arrays [b] [b]"
        );
        let once = doc! { "a": [{ "b": [1, 2] }] };
        assert_eq!(
            made(once, &["a.0.b", "a.b"], false),
            [bson!([1, 1]), bson!([2, 2])]
        );
        // A path that ends on an element which is an array has met that array.
        assert_eq!(
            refused(doc! { "a": [[1], { "b": [2] }] }, &["a.0", "a.b"]),
            "cannot index parallel arrays [b] [0]"
        );
    }

    #[test]
    fn ambiguous_numbers() {
        let text = refused(doc! { "a": [7, { "0": 1 }] }, &["a.0"]);
        assert!(text.ends_with("field: '0' for array: { 0: 7, 1: { 0: 1 } }"));
        assert_eq!(
            made(doc! { "a": [{ "2": 1 }] }, &["a.2"], false),
            [bson!([1])]
        );
        // The earlier element is refused first, for whichever reason.
        let doc = doc! { "a": [{ "c": [1], "b": [2] }, { "0": 1 }] };
        assert_eq!(
            refused(doc, &["a.0", "a.b", "a.c"]),
            "cannot index parallel arrays [c] [b]"
        );
        let doc = doc! { "a": [{ "1": 1 }, { "0": 1 }] };
        assert!(refused(doc, &["a.0", "a.1"]).contains("field: '1'"));
    }

    #[test]
    fn counting_arrays() {
        let doc = doc! { "a": [{ "b": [1] }], "c": { "d": [] }, "e": 1 };
        assert_eq!(
            arrays_met(&doc, &["a.b", "a.0", "c.d", "c.d.x", "e", "f"]),
            4
        );
    }

    #[test]
    fn printed_doubles() {
        for (value, text) in [
            (1.0, "1.0"),
            (-0.0, "-0.0"),
            (0.0001, "0.0001"),
            (0.00001, "1e-05"),
            (1e15, "1000000000000000.0"),
            (-1.5e16, "-1.5e+16"),
            (2.5e300, "2.5e+300"),
            (f64::NAN, "nan"),
            (f64::NEG_INFINITY, "-inf"),
        ] {
            assert_eq!(printed(value), text);
        }
    }

    #[test]
    fn printed_values() {
        let binary = |subtype, bytes: &[u8]| bson::Binary {
            subtype,
            bytes: bytes.to_vec(),
        };
        assert_eq!(
            printed(binary(BinarySubtype::Generic, &[1, 2, 255])),
            "BinData(0, 0102FF)"
        );
        assert_eq!(
            printed(binary(BinarySubtype::Uuid, &[0xab; 16])),
            "UUID(\"abababab-abab-abab-abab-abababababab\")"
        );
        let stamp = bson::Timestamp {
            time: 3,
            increment: 4,
        };
        assert_eq!(printed(stamp), "Timestamp(3, 4)");
        assert_eq!(
            printed(bson!([1, [], {}, { "x": "q\"" }])),
            "[ 1, [], {}, { x: \"q\"\" } ]"
        );
    }

    #[test]
    fn long_text_is_cut_before_a_character() {
        assert_eq!(printed("x".repeat(159)), format!("\"{}\"", "x".repeat(159)));
        assert_eq!(
            printed("x".repeat(160)),
            format!("\"{}...\"", "x".repeat(150))
        );
        let wide = format!("x{}", "\u{e9}".repeat(80));
        let cut = format!("\"x{}...\"", "\u{e9}".repeat(74));
        assert_eq!(printed(wide), cut);
        for shift in 0..4 {
            let mut array = vec![Bson::from("x".repeat(shift))];
            array.resize(200, Bson::from("\u{1f600}"));
            let text = ambiguous_message("0", &array, &plain);
            assert!(text.contains(" .......... "));
        }
    }

    #[test]
    fn values_printed_by_the_caller() {
        let own = |value: &Bson| value.as_document()?.get("mine").map(|_| "MINE".to_owned());
        let array = [bson!([{ "mine": 1 }]), bson!({ "x": 1 })];
        let text = ambiguous_message("0", &array, &own);
        assert!(text.ends_with("{ 0: [ MINE ], 1: { x: 1 } }"));
    }

    #[test]
    fn deep_values_on_a_small_stack() {
        let deep = || {
            let mut value = bson!(1);
            for _ in 0..600 {
                value = bson!([{ "a": value }]);
            }
            let doc = doc! { "a": value };
            let named = vec!["a"; 601].join(".");
            let numbered = vec!["a.0"; 600].join(".");
            for path in [&named, &numbered] {
                let made = keys(&doc, &[path, "z"], false).unwrap();
                assert_eq!(made.keys.len(), 1);
                assert!(made.keys[0][0].as_array().is_some());
                assert_eq!(refusal(&doc, &[path, path]), None);
            }
            let array = [Bson::Document(doc)];
            assert!(ambiguous_message("0", &array, &plain).contains(".........."));
        };
        let thread = std::thread::Builder::new().stack_size(2 << 20);
        thread.spawn(deep).unwrap().join().unwrap();
    }
}
