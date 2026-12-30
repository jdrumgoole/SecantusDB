//! Reading the recorded cases.

use bson::{Bson, JavaScriptCodeWithScope, Regex};
use serde_json::Value as Json;

/// One line of a file of cases.
pub fn parse_json(line: &str) -> Json {
    serde_json::from_str(line).unwrap()
}

/// Extended JSON. Not left to `bson` as a whole because that sorts regex options.
pub fn from_json(v: &Json) -> Bson {
    let text = |v: &Json| v.as_str().unwrap().to_string();
    match v {
        Json::Array(items) => Bson::Array(items.iter().map(from_json).collect()),
        Json::Object(o) => {
            if o.contains_key("$missing") {
                Bson::Null
            } else if let Some(r) = o.get("$regularExpression") {
                Bson::RegularExpression(Regex {
                    pattern: text(&r["pattern"]),
                    options: text(&r["options"]),
                })
            } else if let (Some(code), Some(Bson::Document(scope))) =
                (o.get("$code"), o.get("$scope").map(from_json))
            {
                let code = text(code);
                Bson::JavaScriptCodeWithScope(JavaScriptCodeWithScope { code, scope })
            } else if o.keys().next().is_some_and(|k| k.starts_with('$')) {
                Bson::try_from(v.clone()).unwrap()
            } else {
                let fields = o.iter().map(|(k, v)| (k.clone(), from_json(v)));
                Bson::Document(fields.collect())
            }
        }
        _ => Bson::try_from(v.clone()).unwrap(),
    }
}
