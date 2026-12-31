//! 2d index (section 3).
use super::num::{is_number, num_f64};
use super::textval::{fmt_double, fmt_g};
use bson::Bson;

#[derive(Debug, Clone, PartialEq)]
pub enum FlatVerdict {
    Accept,
    /// full message = head (+ " :: caused by :: " + <doc> when with_doc)
    Refuse {
        code: i32,
        head: String,
        with_doc: bool,
    },
}

fn is_box(b: &Bson) -> bool {
    matches!(b, Bson::Array(_) | Bson::Document(_))
}

fn members(b: &Bson) -> Vec<&Bson> {
    match b {
        Bson::Array(a) => a.iter().collect(),
        Bson::Document(d) => d.iter().map(|(_, v)| v).collect(),
        _ => vec![],
    }
}

pub fn flat_key_problem(v: Option<&Bson>, lo: f64, hi: f64) -> FlatVerdict {
    let b = match v {
        None => return FlatVerdict::Accept,
        Some(b) => b,
    };
    // F1
    if !is_box(b) {
        return FlatVerdict::Accept;
    }
    let m = members(b);
    if m.is_empty() {
        return FlatVerdict::Accept;
    }
    // F2
    if is_number(m[0]) {
        return check_point(b, lo, hi);
    }
    for item in m {
        if !is_box(item) {
            return FlatVerdict::Refuse {
                code: 16804,
                head: "location object expected, location array not in correct format".to_string(),
                with_doc: false,
            };
        }
        if members(item).is_empty() {
            continue;
        }
        let r = check_point(item, lo, hi);
        if r != FlatVerdict::Accept {
            return r;
        }
    }
    FlatVerdict::Accept
}

fn check_point(b: &Bson, lo: f64, hi: f64) -> FlatVerdict {
    let m = members(b);
    if m.len() == 1 {
        return FlatVerdict::Refuse {
            code: 13068,
            head: "geo field only has 1 element".to_string(),
            with_doc: true,
        };
    }
    if !is_number(m[0]) || !is_number(m[1]) {
        return FlatVerdict::Refuse {
            code: 13026,
            head: "geo values must be 'legacy coordinate pairs' for 2d indexes".to_string(),
            with_doc: true,
        };
    }
    let x = num_f64(m[0]).unwrap();
    let y = num_f64(m[1]).unwrap();
    if !(x >= lo && x <= hi && y >= lo && y <= hi) {
        return FlatVerdict::Refuse {
            code: 13027,
            head: format!(
                "point not in interval of [ {}, {} ]",
                fmt_g(lo, 6),
                fmt_g(hi, 6)
            ),
            with_doc: true,
        };
    }
    FlatVerdict::Accept
}

/// The 2d `$near`-centre bounds check.
pub fn flat_centre_problem(lo: f64, hi: f64, centre: (f64, f64)) -> Option<String> {
    let (x, y) = centre;
    if x >= lo && x <= hi && y >= lo && y <= hi {
        None
    } else {
        // The bounds are `%g`, but the centre's coordinates are shown as the
        // doubles they are (`{ 0: 181.0, 1: 2.0 }`, SPEC §6 N6), not `%g`.
        Some(format!(
            "point not in interval of [ {}, {} ] :: caused by :: {{ 0: {}, 1: {} }}",
            fmt_g(lo, 6),
            fmt_g(hi, 6),
            fmt_double(x),
            fmt_double(y)
        ))
    }
}
