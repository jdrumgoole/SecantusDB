//! Every recorded answer in `cases.jsonl`, or in the file named by `CASES`.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

use bson::{Bson, Document};
use secantus_core::array_keys::{keys, refusal, Refusal};
use serde_json::Value;

// ---- the order of values, SPEC 0 ----

fn rank(value: &Bson) -> u8 {
    match value {
        Bson::MinKey => 0,
        Bson::Undefined => 1,
        Bson::Null => 2,
        Bson::Double(_) | Bson::Int32(_) | Bson::Int64(_) | Bson::Decimal128(_) => 3,
        Bson::String(_) | Bson::Symbol(_) => 4,
        Bson::Document(_) => 5,
        Bson::Array(_) => 6,
        Bson::Binary(_) => 7,
        Bson::ObjectId(_) => 8,
        Bson::Boolean(_) => 9,
        Bson::DateTime(_) => 10,
        Bson::Timestamp(_) => 11,
        Bson::RegularExpression(_) => 12,
        Bson::MaxKey => 14,
        _ => 13,
    }
}

/// A number as a sign, its digits without zeros around them, and the power of ten of the first.
/// Infinities have the largest power.
#[derive(PartialEq)]
struct Exact {
    sign: i8,
    power: i64,
    digits: String,
}

/// `None` is NaN.
fn exact(value: &Bson) -> Option<Exact> {
    let text = match value {
        // Enough places for every double to be written exactly.
        Bson::Double(v) => format!("{v:.1080}"),
        other => match other {
            Bson::Int32(v) => v.to_string(),
            Bson::Int64(v) => v.to_string(),
            Bson::Decimal128(v) => v.to_string(),
            _ => unreachable!("not a number"),
        },
    };
    let lower = text.to_lowercase();
    if lower.contains("nan") {
        return None;
    }
    let (sign, size) = match lower.strip_prefix('-') {
        Some(size) => (-1, size),
        None => (1, lower.as_str()),
    };
    if size.starts_with("inf") {
        let (power, digits) = (i64::MAX, String::new());
        return Some(Exact {
            sign,
            power,
            digits,
        });
    }
    let (size, exponent) = size.split_once('e').unwrap_or((size, "0"));
    let (whole, part) = size.split_once('.').unwrap_or((size, ""));
    let all = format!("{whole}{part}");
    let digits = all.trim_start_matches('0');
    if digits.is_empty() {
        let (sign, power, digits) = (0, 0, String::new());
        return Some(Exact {
            sign,
            power,
            digits,
        });
    }
    let zeros = (all.len() - digits.len()) as i64;
    Some(Exact {
        sign,
        power: exponent.parse::<i64>().unwrap() + whole.len() as i64 - zeros,
        digits: digits.trim_end_matches('0').to_owned(),
    })
}

fn compare_numbers(a: &Bson, b: &Bson) -> Ordering {
    match (exact(a), exact(b)) {
        (None, None) => Ordering::Equal,
        (None, _) => Ordering::Less,
        (_, None) => Ordering::Greater,
        (Some(a), Some(b)) => a.sign.cmp(&b.sign).then_with(|| {
            let size = a.power.cmp(&b.power).then_with(|| a.digits.cmp(&b.digits));
            if a.sign < 0 {
                size.reverse()
            } else {
                size
            }
        }),
    }
}

fn compare_entries<'a>(
    a: impl ExactSizeIterator<Item = (&'a str, &'a Bson)>,
    b: impl ExactSizeIterator<Item = (&'a str, &'a Bson)>,
) -> Ordering {
    let lengths = a.len().cmp(&b.len());
    a.zip(b)
        .map(|((x, v), (y, w))| {
            let names = || x.cmp(y);
            rank(v)
                .cmp(&rank(w))
                .then_with(names)
                .then_with(|| compare(v, w))
        })
        .find(|order| order.is_ne())
        .unwrap_or(lengths)
}

fn compare(a: &Bson, b: &Bson) -> Ordering {
    rank(a).cmp(&rank(b)).then_with(|| match (a, b) {
        (Bson::String(a), Bson::String(b)) => a.cmp(b),
        (Bson::Document(a), Bson::Document(b)) => compare_entries(
            a.iter()
                .map(|(k, v)| (k.as_str(), v))
                .collect::<Vec<_>>()
                .into_iter(),
            b.iter()
                .map(|(k, v)| (k.as_str(), v))
                .collect::<Vec<_>>()
                .into_iter(),
        ),
        (Bson::Array(a), Bson::Array(b)) => {
            compare_entries(a.iter().map(|v| ("", v)), b.iter().map(|v| ("", v)))
        }
        (Bson::Binary(a), Bson::Binary(b)) => {
            let key = |v: &bson::Binary| (v.bytes.len(), u8::from(v.subtype), v.bytes.clone());
            key(a).cmp(&key(b))
        }
        (Bson::ObjectId(a), Bson::ObjectId(b)) => a.cmp(b),
        (Bson::Boolean(a), Bson::Boolean(b)) => a.cmp(b),
        (Bson::DateTime(a), Bson::DateTime(b)) => a.cmp(b),
        (Bson::Timestamp(a), Bson::Timestamp(b)) => {
            (a.time, a.increment).cmp(&(b.time, b.increment))
        }
        (Bson::RegularExpression(a), Bson::RegularExpression(b)) => {
            (&a.pattern, &a.options).cmp(&(&b.pattern, &b.options))
        }
        _ if rank(a) == 3 => compare_numbers(a, b),
        _ => Ordering::Equal,
    })
}

#[test]
fn order_of_numbers() {
    let decimal = |text: &str| Bson::Decimal128(text.parse().unwrap());
    let rising = [
        Bson::Double(f64::NAN),
        Bson::Double(f64::NEG_INFINITY),
        Bson::Int32(-20),
        decimal("-1.5"),
        Bson::Double(-0.0),
        Bson::Double(0.1),
        decimal("0.11"),
        Bson::Int64(1 << 53),
        Bson::Int64((1 << 53) + 1),
        decimal("Infinity"),
    ];
    for pair in rising.windows(2) {
        assert_eq!(compare(&pair[0], &pair[1]), Ordering::Less, "{pair:?}");
    }
    assert!(compare(&decimal("1.50"), &Bson::Double(1.5)).is_eq());
}

// ---- the cases ----

struct Question {
    doc: Document,
    paths: Vec<String>,
    directions: Vec<i64>,
}

impl Question {
    fn read(case: &Value) -> Self {
        let pairs = case["paths"].as_array().unwrap();
        Question {
            doc: read_value(&case["doc"]).as_document().unwrap().clone(),
            paths: pairs
                .iter()
                .map(|p| p[0].as_str().unwrap().to_owned())
                .collect(),
            directions: pairs.iter().map(|p| p[1].as_i64().unwrap()).collect(),
        }
    }

    fn compare(&self, a: &[&Bson], b: &[&Bson]) -> Ordering {
        let columns = a.iter().zip(b).zip(&self.directions);
        columns
            .map(|((a, b), direction)| match direction {
                1 => compare(a, b),
                _ => compare(b, a),
            })
            .find(|order| order.is_ne())
            .unwrap_or(Ordering::Equal)
    }
}

fn read_value(value: &Value) -> Bson {
    Bson::try_from(value.clone()).unwrap()
}

/// `Debug` tells apart what `==` does not: the order of fields, -0.0 and 0.0; and NaN is itself.
fn shown<T: std::fmt::Debug>(value: &T) -> String {
    format!("{value:?}")
}

fn shown_refusal(code: i64, message: &str) -> String {
    format!("refused {code}: {message}")
}

fn expected_refusal(answer: &Value) -> Option<String> {
    let code = answer.get("code")?.as_i64()?;
    Some(shown_refusal(code, answer["message"].as_str()?))
}

fn index_refusal(refused: &Refusal) -> String {
    let code = match refused {
        Refusal::TwoArrays { .. } => 171,
        Refusal::Ambiguous { .. } => 16746,
    };
    shown_refusal(code, &refused.index_message(&|_| None))
}

/// The answer expected and the one given.
fn index_case(case: &Value) -> (String, String) {
    let question = Question::read(case);
    let paths: Vec<&str> = question.paths.iter().map(String::as_str).collect();
    let answer = &case["answer"];
    let expected = expected_refusal(answer).unwrap_or_else(|| {
        let spread = answer["multiKeyPaths"].as_object().unwrap();
        let spread: BTreeMap<&str, BTreeSet<&str>> = spread
            .iter()
            .map(|(path, at)| {
                let at = at.as_array().unwrap().iter();
                (path.as_str(), at.map(|p| p.as_str().unwrap()).collect())
            })
            .collect();
        shown(&(read_value(&answer["keys"]), spread))
    });
    let sparse = case["sparse"].as_bool().unwrap();
    let given = match keys(&question.doc, &paths, sparse) {
        Err(refused) => index_refusal(&refused),
        Ok(mut made) => {
            // A stable sort, so that of equal keys the first made is the one kept.
            made.keys.sort_by(|a, b| question.compare(a, b));
            made.keys.dedup_by(|b, a| question.compare(a, b).is_eq());
            let owned = |key: &Vec<&Bson>| Bson::Array(key.iter().map(|v| (*v).clone()).collect());
            let stored = Bson::Array(made.keys.iter().map(owned).collect());
            let spread: BTreeMap<&str, BTreeSet<&str>> = paths
                .iter()
                .zip(&made.spread)
                .map(|(path, at)| (*path, at.iter().map(|part| up_to(path, *part)).collect()))
                .collect();
            shown(&(stored, spread))
        }
    };
    (expected, given)
}

fn up_to(path: &str, part: usize) -> &str {
    let end = path.match_indices('.').nth(part);
    end.map_or(path, |(end, _)| &path[..end])
}

fn sort_case(case: &Value) -> (String, String) {
    let question = Question::read(case);
    let paths: Vec<&str> = question.paths.iter().map(String::as_str).collect();
    let answer = &case["answer"];
    let expected = expected_refusal(answer).unwrap_or_else(|| shown(&read_value(&answer["key"])));
    let given = match keys(&question.doc, &paths, false) {
        Err(Refusal::TwoArrays { .. }) => {
            shown_refusal(2, "cannot sort with keys that are parallel arrays")
        }
        Err(refused) => index_refusal(&refused),
        Ok(made) => {
            // `min_by` returns the first of equals.
            let first = made.keys.iter().min_by(|a, b| question.compare(a, b));
            shown(&Bson::Array(
                first.unwrap().iter().map(|v| (*v).clone()).collect(),
            ))
        }
    };
    (expected, given)
}

/// `refusal` must say what `keys` says.
fn refusals_agree(case: &Value) -> bool {
    let question = Question::read(case);
    let paths: Vec<&str> = question.paths.iter().map(String::as_str).collect();
    // Not `==`: an array printed in a message may hold a NaN.
    shown(&keys(&question.doc, &paths, false).err()) == shown(&refusal(&question.doc, &paths))
}

#[test]
fn recorded_answers() {
    let file = std::env::var("CASES").unwrap_or_else(|_| {
        concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/fixtures/mongod_recorded/array_keys.jsonl"
        )
        .to_owned()
    });
    let text = std::fs::read_to_string(&file).unwrap();
    let (mut right, mut wrong) = (0, Vec::new());
    let mut skipped: BTreeMap<String, usize> = BTreeMap::new();
    let mut total = 0;
    for line in text.lines().filter(|line| !line.trim().is_empty()) {
        total += 1;
        let case: Value = serde_json::from_str(line).unwrap();
        let kind = case["kind"].as_str().unwrap();
        let (expected, given) = match kind {
            "index" => index_case(&case),
            "sort" => sort_case(&case),
            other => {
                let reason = match other {
                    "top" | "ties" | "where" => "SPEC 4 ($top and the like) is not built here",
                    "spec-index" | "spec-sort" => {
                        "which paths are accepted (1.7) is not built here"
                    }
                    "wrap" => "the words in front of a message are not built here",
                    _ => "unknown kind",
                };
                *skipped.entry(format!("{other}: {reason}")).or_default() += 1;
                continue;
            }
        };
        if expected == given && refusals_agree(&case) {
            right += 1;
        } else {
            wrong.push(format!("{}\n  want {expected}\n  got  {given}", case["id"]));
        }
    }
    println!("{total} cases: {right} right, {} wrong", wrong.len());
    for (reason, count) in &skipped {
        println!("skipped {count}: {reason}");
    }
    assert_eq!(total, right + wrong.len() + skipped.values().sum::<usize>());
    let shown: Vec<_> = wrong.iter().take(10).cloned().collect();
    assert!(
        wrong.is_empty(),
        "{} wrong\n{}",
        wrong.len(),
        shown.join("\n")
    );
    assert!(skipped.is_empty() && right > 0);
}
