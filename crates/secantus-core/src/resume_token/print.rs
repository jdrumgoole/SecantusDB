//! Printing a token in a message, the way the server does it. That has two styles: one for the
//! token, and one for whatever is in the scope of a code in it.

use crate::index_key::number::{decimal, DecimalParts};
use crate::index_key::raw::lone_value;
use bson::spec::BinarySubtype;
use bson::{Array, Bson, DateTime, Decimal128, Document};
use std::fmt::Write;

/// Containers inside containers that are printed. BSON that a server takes is less deep.
const DEPTH_LIMIT: usize = 250;

/// How the engine prints values of its own.
type Hook<'a> = &'a dyn Fn(&Bson) -> Option<String>;

pub fn document(doc: &Document, hook: Hook) -> String {
    let mut printer = Printer {
        out: String::new(),
        hook,
        depth: 0,
    };
    printer.document(doc, false);
    printer.out
}

struct Printer<'a> {
    out: String,
    hook: Hook<'a>,
    depth: usize,
}

impl Printer<'_> {
    fn push(&mut self, text: impl std::fmt::Display) {
        // Writing to a string does not fail.
        let _ = write!(self.out, "{text}");
    }

    fn document(&mut self, doc: &Document, in_scope: bool) {
        self.container(['{', '}'], in_scope && !doc.is_empty(), |p| {
            for (i, (name, v)) in doc.iter().enumerate() {
                p.push(if i > 0 { ", " } else { "" });
                p.push(name);
                p.push(": ");
                p.value(v, in_scope);
            }
        });
    }

    fn array(&mut self, items: &Array, in_scope: bool) {
        self.container(['[', ']'], in_scope && !items.is_empty(), |p| {
            for (i, v) in items.iter().enumerate() {
                p.push(if i > 0 { ", " } else { "" });
                p.value(v, in_scope);
            }
        });
    }

    fn container(&mut self, ends: [char; 2], spaced: bool, inside: impl FnOnce(&mut Self)) {
        let space = if spaced { " " } else { "" };
        self.push(ends[0]);
        self.push(space);
        self.depth += 1;
        if self.depth <= DEPTH_LIMIT {
            inside(self);
        } else {
            self.push("...");
        }
        self.depth -= 1;
        self.push(space);
        self.push(ends[1]);
    }

    fn value(&mut self, v: &Bson, in_scope: bool) {
        if let Some(text) = (self.hook)(v) {
            self.out.push_str(&text);
            return;
        }
        match v {
            Bson::Document(doc) => self.document(doc, in_scope),
            Bson::Array(items) => self.array(items, in_scope),
            Bson::JavaScriptCodeWithScope(code) => {
                if in_scope {
                    self.push(format_args!("CodeWScope( {}, ", code.code));
                } else {
                    self.push(format_args!("CodeWScope(\"{}\", ", code.code));
                }
                self.document(&code.scope, true);
                self.push(")");
            }
            _ if in_scope => self.simple_in_scope(v),
            _ => self.simple(v),
        }
    }

    fn simple(&mut self, v: &Bson) {
        match v {
            Bson::Double(d) => self.push(six_digits(*d)),
            Bson::Int32(n) => self.push(n),
            Bson::Int64(n) => self.push(n),
            Bson::Decimal128(d) => self.push(sound_decimal(d)),
            Bson::String(s) => self.push(format_args!("\"{s}\"")),
            Bson::Symbol(s) => self.push(format_args!("Symbol(\"{s}\")")),
            Bson::Boolean(b) => self.push(b),
            Bson::Null => self.push("null"),
            Bson::Undefined => self.push("undefined"),
            Bson::MinKey => self.push("MinKey"),
            Bson::MaxKey => self.push("MaxKey"),
            Bson::RegularExpression(r) => {
                self.push(format_args!("/{}/{}", r.pattern, r.options));
            }
            Bson::JavaScriptCode(code) => self.push(format_args!("Code(\"{code}\")")),
            Bson::Timestamp(t) => {
                self.push(format_args!("Timestamp({}, {})", t.time, t.increment));
            }
            Bson::Binary(b) => {
                self.push(format_args!("BinData({}, \"", u8::from(b.subtype)));
                if b.subtype == BinarySubtype::BinaryOld {
                    // Its inner length, which `bson` takes off.
                    self.hex(&(b.bytes.len() as u32).to_le_bytes());
                }
                self.hex(&b.bytes);
                self.push("\")");
            }
            Bson::ObjectId(id) => self.push(id),
            Bson::DateTime(date) => self.date(*date),
            Bson::DbPointer(_) => self.pointer(v),
            // Printed by `value`.
            Bson::Document(_) | Bson::Array(_) | Bson::JavaScriptCodeWithScope(_) => {}
        }
    }

    fn simple_in_scope(&mut self, v: &Bson) {
        match v {
            Bson::Double(d) => self.push(shortest(*d)),
            Bson::JavaScriptCode(code) => self.push(code),
            Bson::ObjectId(id) => self.push(format_args!("ObjectId('{id}')")),
            Bson::DateTime(date) => {
                self.push(format_args!("new Date({})", date.timestamp_millis()));
            }
            Bson::Binary(b) if b.subtype == BinarySubtype::Uuid && b.bytes.len() == 16 => {
                self.push("UUID(\"");
                for (i, byte) in b.bytes.iter().enumerate() {
                    self.push(if matches!(i, 4 | 6 | 8 | 10) { "-" } else { "" });
                    self.push(format_args!("{byte:02x}"));
                }
                self.push("\")");
            }
            Bson::Binary(b) => {
                self.push(format_args!("BinData({}, ", u8::from(b.subtype)));
                self.hex(&b.bytes);
                self.push(")");
            }
            _ => self.simple(v),
        }
    }

    fn hex(&mut self, bytes: &[u8]) {
        self.out.reserve(2 * bytes.len());
        for b in bytes {
            for digit in [b >> 4, b & 15] {
                self.out.push(b"0123456789ABCDEF"[digit as usize] as char);
            }
        }
    }

    fn date(&mut self, date: DateTime) {
        // `bson` leaves out a fraction of zero; the server always has three digits.
        let text = date.try_to_rfc3339_string().ok();
        match text.as_deref().and_then(|text| text.get(..19)) {
            Some(seconds) => {
                let millis = date.timestamp_millis().rem_euclid(1000);
                self.push(format_args!("{seconds}.{millis:03}Z"));
            }
            None => self.push("illegal date"),
        }
    }

    fn pointer(&mut self, v: &Bson) {
        // Length, namespace, NUL and twelve bytes of id.
        let value = lone_value(v).unwrap_or_default();
        let namespace = value.get(4..value.len().saturating_sub(13));
        let id = value.last_chunk::<12>();
        if let (Some(namespace), Some(id)) = (namespace, id) {
            let id = bson::oid::ObjectId::from_bytes(*id);
            let namespace = String::from_utf8_lossy(namespace);
            self.push(format_args!("DBRef(\"{namespace}\", {id})"));
        }
    }
}

/// `bson` prints the digits of a coefficient that is too long, but such a decimal is zero.
fn sound_decimal(d: &Decimal128) -> Decimal128 {
    match DecimalParts::of(d) {
        DecimalParts::Finite {
            negative,
            coefficient,
            exponent,
        } => decimal(negative, coefficient, exponent),
        _ => *d,
    }
}

/// The names of the doubles that are not finite.
fn not_finite(d: f64) -> &'static str {
    match d {
        f64::INFINITY => "inf",
        f64::NEG_INFINITY => "-inf",
        _ => "nan",
    }
}

/// A double as C prints it with `%g`: six digits, no zeros at the end, and an exponent when it
/// has more than six digits before the point or over three zeros after it.
fn six_digits(d: f64) -> String {
    if !d.is_finite() {
        return not_finite(d).into();
    }
    // Round first: that may change the exponent.
    let text = format!("{d:.5e}");
    let (digits, exponent) = text.split_once('e').unwrap_or((&text, "0"));
    let exponent: i32 = exponent.parse().unwrap_or(0);
    let trim = |s: &str| s.trim_end_matches('0').trim_end_matches('.').to_string();
    if (-4..6).contains(&exponent) {
        let fixed = format!("{d:.*}", (5 - exponent) as usize);
        return if fixed.contains('.') {
            trim(&fixed)
        } else {
            fixed
        };
    }
    trim(digits) + &signed_exponent(exponent)
}

/// With a sign and at least two digits.
fn signed_exponent(exponent: i32) -> String {
    format!("e{exponent:+03}")
}

/// A double with as few digits as tell it from all others, and always a mark of being one.
fn shortest(d: f64) -> String {
    if !d.is_finite() {
        return not_finite(d).into();
    }
    let text = format!("{d:?}");
    match text.split_once('e') {
        Some((digits, exponent)) => {
            let digits = digits.strip_suffix(".0").unwrap_or(digits);
            digits.to_string() + &signed_exponent(exponent.parse().unwrap_or(0))
        }
        None => text,
    }
}
