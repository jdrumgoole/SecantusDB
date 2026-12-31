//! Section 4: the text of a value / document.
use bson::{Bson, Document};

/// BSON type name used in mongod error messages.
pub fn type_name(b: &Bson) -> &'static str {
    match b {
        Bson::Double(_) => "double",
        Bson::String(_) => "string",
        Bson::Array(_) => "array",
        Bson::Document(_) => "object",
        Bson::Boolean(_) => "bool",
        Bson::Null => "null",
        Bson::RegularExpression(_) => "regex",
        Bson::JavaScriptCode(_) => "javascript",
        Bson::JavaScriptCodeWithScope(_) => "javascriptWithScope",
        Bson::Int32(_) => "int",
        Bson::Int64(_) => "long",
        Bson::Timestamp(_) => "timestamp",
        Bson::Binary(_) => "binData",
        Bson::ObjectId(_) => "objectId",
        Bson::DateTime(_) => "date",
        Bson::Symbol(_) => "symbol",
        Bson::Decimal128(_) => "decimal",
        Bson::Undefined => "undefined",
        Bson::MaxKey => "maxKey",
        Bson::MinKey => "minKey",
        Bson::DbPointer(_) => "dbPointer",
    }
}

/// %g formatting (C printf semantics), given significant-digit precision.
pub fn fmt_g(x: f64, prec: usize) -> String {
    if x.is_nan() {
        return "nan".to_string();
    }
    if x.is_infinite() {
        return if x < 0.0 {
            "-inf".to_string()
        } else {
            "inf".to_string()
        };
    }
    let p = if prec == 0 { 1 } else { prec };
    let es = format!("{:.*e}", p - 1, x);
    let epos = es.find('e').unwrap();
    let exp: i32 = es[epos + 1..].parse().unwrap();
    if exp >= -4 && exp < p as i32 {
        let dec = (p as i32 - 1 - exp).max(0) as usize;
        let s = format!("{:.*}", dec, x);
        strip_zeros(&s)
    } else {
        let mant = strip_zeros(&es[..epos]);
        let sign = if exp < 0 { '-' } else { '+' };
        format!("{}e{}{:02}", mant, sign, exp.abs())
    }
}

fn strip_zeros(s: &str) -> String {
    if !s.contains('.') {
        return s.to_string();
    }
    let t = s.trim_end_matches('0');
    let t = t.trim_end_matches('.');
    t.to_string()
}

/// Render a double exactly as mongod does inside a document/value (%.16g + ".0" rule).
pub fn fmt_double(x: f64) -> String {
    let s = fmt_g(x, 16);
    if s == "nan" || s == "inf" || s == "-inf" {
        return s;
    }
    if !s.contains('.') && !s.contains('e') {
        format!("{}.0", s)
    } else {
        s
    }
}

/// Truncate a UTF-8 string to at most `keep` *bytes*, emitting trailing incomplete
/// bytes as \xNN. Returns (text, truncated?) where truncated means more bytes existed.
fn truncate_string(s: &str, keep: usize, trunc_at: usize) -> String {
    let bytes = s.as_bytes();
    if bytes.len() < trunc_at {
        return s.to_string();
    }
    // keep first `keep` bytes
    let slice = &bytes[..keep];
    // decode valid prefix
    let mut out = String::new();
    match std::str::from_utf8(slice) {
        Ok(valid) => out.push_str(valid),
        Err(e) => {
            let good = e.valid_up_to();
            out.push_str(std::str::from_utf8(&slice[..good]).unwrap());
            for b in &slice[good..] {
                out.push_str(&format!("\\x{:02x}", b));
            }
        }
    }
    out.push_str("...");
    out
}

fn hex_upper(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push_str(&format!("{:02X}", b));
    }
    s
}

/// Render a value to mongod text. `depth` starts at 0 for the top value.
pub fn fmt_value(b: &Bson, depth: usize) -> String {
    match b {
        Bson::Null => "null".to_string(),
        Bson::Undefined => "undefined".to_string(),
        Bson::MinKey => "MinKey".to_string(),
        Bson::MaxKey => "MaxKey".to_string(),
        Bson::Boolean(v) => {
            if *v {
                "true".to_string()
            } else {
                "false".to_string()
            }
        }
        Bson::Int32(v) => v.to_string(),
        Bson::Int64(v) => v.to_string(),
        Bson::Double(v) => fmt_double(*v),
        Bson::Decimal128(d) => d.to_string(),
        Bson::String(s) => format!("\"{}\"", truncate_string(s, 150, 160)),
        Bson::Symbol(s) => format!("\"{}\"", truncate_string(s, 150, 160)),
        Bson::RegularExpression(r) => format!("/{}/{}", r.pattern, r.options),
        Bson::JavaScriptCode(c) => truncate_string(c, 70, 80),
        Bson::JavaScriptCodeWithScope(cws) => {
            format!(
                "CodeWScope( {}, {})",
                cws.code,
                fmt_doc(&cws.scope, depth + 1)
            )
        }
        Bson::ObjectId(o) => format!("ObjectId('{}')", o.to_hex()),
        Bson::DateTime(d) => format!("new Date({})", d.timestamp_millis()),
        Bson::Timestamp(t) => format!("Timestamp({}, {})", t.time, t.increment),
        Bson::DbPointer(_) => {
            // Not reachable from the cases; best-effort rendering via debug.
            format!("{:?}", b)
        }
        Bson::Binary(bin) => {
            let st: u8 = bin.subtype.into();
            if st == 4 && bin.bytes.len() == 16 {
                let b = &bin.bytes;
                format!(
                    "UUID(\"{}\")",
                    format!(
                        "{}-{}-{}-{}-{}",
                        hex_upper(&b[0..4]).to_lowercase(),
                        hex_upper(&b[4..6]).to_lowercase(),
                        hex_upper(&b[6..8]).to_lowercase(),
                        hex_upper(&b[8..10]).to_lowercase(),
                        hex_upper(&b[10..16]).to_lowercase(),
                    )
                )
            } else {
                let hex = if bin.bytes.len() > 80 {
                    format!("{}...", hex_upper(&bin.bytes[..70]))
                } else {
                    hex_upper(&bin.bytes)
                };
                format!("BinData({}, {})", st, hex)
            }
        }
        Bson::Array(a) => fmt_array(a, depth),
        Bson::Document(d) => fmt_doc(d, depth),
    }
}

pub fn fmt_array(a: &[Bson], depth: usize) -> String {
    if a.is_empty() {
        return "[]".to_string();
    }
    if depth > 100 {
        return "[ ... ]".to_string();
    }
    let parts: Vec<String> = a.iter().map(|v| fmt_value(v, depth + 1)).collect();
    format!("[ {} ]", parts.join(", "))
}

pub fn fmt_doc(d: &Document, depth: usize) -> String {
    if d.is_empty() {
        return "{}".to_string();
    }
    if depth > 100 {
        return "{ ... }".to_string();
    }
    let parts: Vec<String> = d
        .iter()
        .map(|(k, v)| format!("{}: {}", k, fmt_value(v, depth + 1)))
        .collect();
    format!("{{ {} }}", parts.join(", "))
}
