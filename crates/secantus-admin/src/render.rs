//! The templates: the Python console's Jinja files, compiled into the
//! binary and rendered by `minijinja`.
//!
//! Every `.html` template is auto-escaped, and no page builds HTML any other
//! way: a database, collection or field name reaches a page only as a
//! template value. Undefined names are errors (`UndefinedBehavior::Strict`),
//! so a template that reads something its handler never set fails its test
//! instead of rendering a blank.

use minijinja::value::Value;
use minijinja::{AutoEscape, Environment, Error, ErrorKind, UndefinedBehavior};
use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};

use crate::format;

macro_rules! template {
    ($name:literal) => {
        ($name, include_str!(concat!("../templates/", $name)))
    };
}

const TEMPLATES: &[(&str, &str)] = &[
    template!("base.html"),
    template!("pages/dashboard.html"),
    template!("pages/databases.html"),
    template!("pages/collections.html"),
    template!("pages/collection.html"),
    template!("pages/document.html"),
    template!("pages/server.html"),
    template!("pages/error.html"),
    template!("pages/login.html"),
    template!("pages/insert.html"),
    template!("pages/indexes.html"),
    template!("pages/explain.html"),
    template!("pages/schema.html"),
    template!("pages/geo.html"),
    template!("pages/query.html"),
    template!("pages/changestream.html"),
    template!("pages/connections.html"),
    template!("pages/cursors.html"),
    template!("pages/logs.html"),
    template!("pages/oplog.html"),
    template!("pages/profiler.html"),
    template!("pages/users.html"),
    template!("pages/roles.html"),
    template!("pages/maintenance.html"),
    template!("pages/backup.html"),
    template!("partials/_macros.html"),
    template!("partials/doc_row.html"),
    template!("partials/doc_view_modal.html"),
    template!("partials/doc_edit_modal.html"),
    template!("partials/doc_delete_modal.html"),
    template!("partials/error_modal.html"),
    template!("partials/indexes_rows.html"),
    template!("partials/index_drop_modal.html"),
    template!("partials/connections_rows.html"),
    template!("partials/connection_kill_modal.html"),
    template!("partials/cursors_rows.html"),
    template!("partials/cursor_kill_modal.html"),
    template!("partials/logs_lines.html"),
    template!("partials/oplog_rows.html"),
    template!("partials/user_password_modal.html"),
    template!("partials/user_roles_modal.html"),
    template!("partials/user_drop_modal.html"),
    template!("partials/role_edit_modal.html"),
    template!("partials/role_drop_modal.html"),
    template!("partials/maintenance_drop_db_modal.html"),
    template!("partials/maintenance_drop_coll_modal.html"),
];

/// Everything but RFC 3986's unreserved characters is encoded, `/`
/// included: a name is one path segment, or one query value, whatever is in
/// it.
const SEGMENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');

/// `text` as one URL path segment or query value.
pub fn encode_segment(text: &str) -> String {
    utf8_percent_encode(text, SEGMENT).to_string()
}

fn number(value: &Value, filter: &str) -> Result<f64, Error> {
    if value.is_none() {
        return Ok(0.0);
    }
    f64::try_from(value.clone()).map_err(|_| {
        Error::new(
            ErrorKind::InvalidOperation,
            format!("{filter} takes a number, not {}", value.kind()),
        )
    })
}

/// The compiled templates.
pub struct Templates {
    env: Environment<'static>,
}

impl Templates {
    /// Compile every template. A template that does not parse is a build
    /// defect, reported here once rather than on the first request for it.
    pub fn new() -> Result<Templates, String> {
        let mut env = Environment::new();
        env.set_undefined_behavior(UndefinedBehavior::Strict);
        env.set_auto_escape_callback(|name| {
            if name.ends_with(".html") {
                AutoEscape::Html
            } else {
                AutoEscape::None
            }
        });
        env.add_filter("humanize_bytes", |v: Value| -> Result<String, Error> {
            Ok(format::humanize_bytes(number(&v, "humanize_bytes")?))
        });
        env.add_filter("format_count", |v: Value| -> Result<String, Error> {
            Ok(format::format_count(number(&v, "format_count")? as i64))
        });
        // The result goes through auto-escaping like any other string; it
        // holds nothing HTML reads as markup.
        env.add_filter("uri", |v: Value| -> String {
            match v.as_str() {
                Some(s) => encode_segment(s),
                None => encode_segment(&v.to_string()),
            }
        });
        for (name, source) in TEMPLATES {
            env.add_template(name, source)
                .map_err(|e| format!("template {name}: {e:#}"))?;
        }
        Ok(Templates { env })
    }

    /// Render `name` with `context`.
    pub fn render(&self, name: &str, context: &serde_json::Value) -> Result<String, String> {
        self.env
            .get_template(name)
            .and_then(|t| t.render(context))
            .map_err(|e| format!("template {name}: {e:#}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_segment_keeps_only_unreserved_characters() {
        assert_eq!(encode_segment("plain-Name_1.x~"), "plain-Name_1.x~");
        assert_eq!(encode_segment("a/b c?d#e%f&g"), "a%2Fb%20c%3Fd%23e%25f%26g");
        assert_eq!(encode_segment("<script>"), "%3Cscript%3E");
        assert_eq!(encode_segment("é"), "%C3%A9");
    }

    #[test]
    fn html_templates_escape_what_they_are_given() {
        let t = Templates::new().unwrap();
        let html = t
            .render(
                "pages/error.html",
                &json!({
                    "title": "<b>t</b>",
                    "active": "",
                    "nav_locked": false,
                    "login": {"user": "<i>u</i>", "db": "admin"},
                    "form_token": "tok",
                    "server": {"uri": "mongodb://h:1", "label": "L"},
                    "summary": "<script>alert(1)</script>",
                    "back": "/db?x=\"y\"",
                }),
            )
            .unwrap();
        assert!(!html.contains("<script>alert(1)</script>"));
        assert!(html.contains("&lt;i&gt;u&lt;&#x2f;i&gt;@admin") && !html.contains("<i>u</i>"));
        // minijinja escapes `/` too.
        assert!(html.contains("&lt;script&gt;alert(1)&lt;&#x2f;script&gt;"));
        assert!(html.contains("&lt;b&gt;t&lt;&#x2f;b&gt;"));
        assert!(!html.contains("x=\"y\""));
    }

    #[test]
    fn what_was_typed_is_data_in_the_insert_pages_script_attribute() {
        let t = Templates::new().unwrap();
        let hostile = "'x\"</script><script>alert(1)</script>&";
        let html = t
            .render(
                "pages/insert.html",
                &json!({
                    "title": "Insert",
                    "active": "insert",
                    "nav_locked": false,
                    "login": null,
                    "form_token": "tok",
                    "server": {"uri": "mongodb://h:1", "label": "L"},
                    "databases": [hostile],
                    "form": {"db": hostile, "coll": hostile, "docs": hostile},
                    "errors": [hostile],
                    "result": {"inserted_count": 2, "json": hostile},
                }),
            )
            .unwrap();
        // The attribute is single-quoted: no quote of either kind, and no
        // tag, comes out of the JSON in it as itself.
        let attribute = html
            .split("x-data='insertPage(")
            .nth(1)
            .unwrap()
            .split(")'")
            .next()
            .unwrap();
        assert!(!attribute.contains('\''), "{attribute}");
        assert!(
            !attribute.contains('<') && !attribute.contains('>'),
            "{attribute}"
        );
        assert!(!html.contains("</script><script>"), "{html}");
        assert!(!html.contains("<script>alert(1)"));
        assert!(html.contains("— 2 docs into"));
    }

    #[test]
    fn a_name_the_handler_did_not_set_is_an_error() {
        let t = Templates::new().unwrap();
        let err = t.render("pages/error.html", &json!({})).unwrap_err();
        assert!(err.contains("undefined"), "{err}");
    }
}
