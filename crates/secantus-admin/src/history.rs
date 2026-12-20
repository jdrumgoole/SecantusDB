//! The query page's history: what is kept of a submission, and what is
//! never kept.
//!
//! The Python console kept its history in SQLite under `~/.secantus/`.
//! This one is part of the server, and keeps it in the server's own store
//! ([`crate::Backend::history_record`]), a few entries for each user.
//!
//! An entry is the form that was submitted, as a JSON object of its
//! fields, so that a click puts it back in the form. It is made here, and
//! two things are done to it before the store sees it:
//!
//! * the console's token is not a field of it, and if the token was typed
//!   into a field it is blanked;
//! * credentials are blanked ([`redact`]). A `createUser` typed into the
//!   runCommand box is remembered as a `createUser`, with `"<redacted>"`
//!   where its password was.
//!
//! Redaction is by the name of a field, at any depth: what is under a key
//! that looks like a credential's (`pwd`, `password`, `secret`, `token`,
//! ...) is blanked, and so is the `payload` (and `key`) of an
//! authentication command (`saslStart`, `saslContinue`, `authenticate`),
//! which is the conversation's proof. It errs on the side of blanking: a
//! filter on a field called `password` is remembered with its value
//! blanked, and has to be typed again.

use serde_json::{Map, Value};

use crate::session::Login;

/// How many entries the store keeps for one user.
pub const KEPT: usize = 50;

/// How many of them the page lists.
pub const SHOWN: usize = 20;

/// The longest entry that is kept, in bytes. A longer submission runs, and
/// is not remembered.
pub const MOST_BYTES: usize = 256 * 1024;

/// What stands where a credential was.
pub const REDACTED: &str = "<redacted>";

/// Whose history a visit's is: the user who logged in, by name and
/// authentication database, or on a server without access control, where
/// there are no users, the one history there is.
pub fn owner(login: Option<&Login>) -> String {
    match login {
        Some(login) => format!("{}@{}", login.user, login.db),
        None => String::new(),
    }
}

/// Whether what is under `key` is a credential by the key's name.
fn names_a_credential(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    [
        "pwd",
        "password",
        "passwd",
        "passphrase",
        "secret",
        "token",
        "credential",
        "apikey",
        "api_key",
        "privatekey",
        "private_key",
    ]
    .iter()
    .any(|word| key.contains(word))
}

/// The commands that carry an authentication conversation.
fn is_authentication(command: &str) -> bool {
    [
        "saslstart",
        "saslcontinue",
        "authenticate",
        "copydbsaslstart",
    ]
    .contains(&command.to_ascii_lowercase().as_str())
}

/// Blank every credential under `value`. Whether anything was blanked.
fn blank(value: &mut Value, authentication: bool) -> bool {
    match value {
        Value::Object(fields) => blank_fields(fields, authentication),
        Value::Array(items) => {
            let mut blanked = false;
            for item in items {
                blanked |= blank(item, authentication);
            }
            blanked
        }
        _ => false,
    }
}

fn blank_fields(fields: &mut Map<String, Value>, authentication: bool) -> bool {
    // A command is named by its first field: one that authenticates
    // carries its proof under names that say nothing (`payload`, `key`).
    let authentication = authentication
        || fields
            .keys()
            .next()
            .is_some_and(|first| is_authentication(first));
    let mut blanked = false;
    for (key, value) in fields.iter_mut() {
        let proof = authentication && (key == "payload" || key == "key");
        if proof || names_a_credential(key) {
            *value = Value::String(REDACTED.to_string());
            blanked = true;
        } else {
            blanked |= blank(value, authentication);
        }
    }
    blanked
}

/// `text`, a field of a form that the server accepted, without the
/// credentials in it. Text with none is returned as it was typed; text
/// that had some is written out again with each blanked. Text that is not
/// JSON has no fields to judge by, and is not kept at all.
pub fn redact(text: &str) -> String {
    if text.trim().is_empty() {
        return text.to_string();
    }
    let Ok(mut value) = serde_json::from_str::<Value>(text) else {
        return REDACTED.to_string();
    };
    if !blank(&mut value, false) {
        return text.to_string();
    }
    serde_json::to_string_pretty(&value).unwrap_or_else(|_| REDACTED.to_string())
}

/// The entry for a submitted form: a JSON object of `fields`, in order.
/// `documents` names the fields that hold Extended JSON, which are
/// redacted; the others (a database's name, a limit) are kept as typed.
/// `token`, the console's own, is blanked wherever it appears.
pub fn payload(fields: &[(&str, &str)], documents: &[&str], token: &str) -> String {
    let mut entry = Map::new();
    for (name, value) in fields {
        let kept = if documents.contains(name) {
            redact(value)
        } else {
            (*value).to_string()
        };
        let kept = if token.is_empty() {
            kept
        } else {
            kept.replace(token, REDACTED)
        };
        entry.insert((*name).to_string(), Value::String(kept));
    }
    Value::Object(entry).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn value(text: &str) -> Value {
        serde_json::from_str(text).unwrap()
    }

    #[test]
    fn text_without_credentials_is_kept_as_it_was_typed() {
        for text in [
            "",
            "  ",
            "{}",
            "{ \"status\":   \"active\" }",
            "[{\"$match\": {\"qty\": {\"$gt\": 5}}},\n {\"$count\": \"n\"}]",
            "{\"serverStatus\": 1}",
            // A payload that is not an authentication's is data.
            "{\"insert\": \"c\", \"documents\": [{\"payload\": \"x\", \"key\": 1}]}",
        ] {
            assert_eq!(redact(text), text, "{text}");
        }
    }

    #[test]
    fn a_password_is_blanked_wherever_it_is() {
        let kept = value(&redact(
            r#"{"createUser": "ann", "pwd": "hunter2", "roles": [{"role": "read", "db": "shop"}],
                "customData": {"apiKey": "k-123", "note": "kept"}}"#,
        ));
        assert_eq!(
            kept,
            value(
                r#"{"createUser": "ann", "pwd": "<redacted>",
                    "roles": [{"role": "read", "db": "shop"}],
                    "customData": {"apiKey": "<redacted>", "note": "kept"}}"#
            )
        );
        for (text, gone) in [
            (r#"{"updateUser": "ann", "pwd": "s3cret"}"#, "s3cret"),
            (r#"{"updateUser": "ann", "PWD": "s3cret"}"#, "s3cret"),
            (r#"{"x": [{"y": {"Password": "s3cret"}}]}"#, "s3cret"),
            (
                r#"{"find": "users", "filter": {"password": "s3cret"}}"#,
                "s3cret",
            ),
            (
                r#"{"a": {"oldPassword": {"$binary": {"base64": "czNjcmV0", "subType": "00"}}}}"#,
                "czNjcmV0",
            ),
            (r#"{"clientSecret": "s3cret"}"#, "s3cret"),
            (r#"{"sessionToken": "s3cret"}"#, "s3cret"),
            (r#"{"awsCredentials": {"id": "s3cret"}}"#, "s3cret"),
            (r#"[{"$match": {"passwd": "s3cret"}}]"#, "s3cret"),
        ] {
            let kept = redact(text);
            assert!(!kept.contains(gone), "{text} kept as {kept}");
            assert!(kept.contains(REDACTED), "{text} kept as {kept}");
        }
    }

    #[test]
    fn an_authentication_is_kept_without_its_proof() {
        let start = redact(
            r#"{"saslStart": 1, "mechanism": "SCRAM-SHA-256",
                "payload": {"$binary": {"base64": "biwsbj1yb290LHI9YWJj", "subType": "00"}}}"#,
        );
        assert_eq!(
            value(&start),
            value(r#"{"saslStart": 1, "mechanism": "SCRAM-SHA-256", "payload": "<redacted>"}"#)
        );
        let cont = redact(r#"{"saslContinue": 1, "conversationId": 1, "payload": "Yz1iaXdz"}"#);
        assert!(!cont.contains("Yz1iaXdz"), "{cont}");
        let old = redact(r#"{"authenticate": 1, "user": "u", "nonce": "n", "key": "abcdef"}"#);
        assert!(!old.contains("abcdef"), "{old}");
        assert!(old.contains("\"user\": \"u\""), "{old}");
    }

    #[test]
    fn what_is_not_json_is_not_kept() {
        assert_eq!(redact("{\"pwd\": \"hunter2\""), REDACTED);
        assert_eq!(redact("pwd=hunter2"), REDACTED);
    }

    #[test]
    fn an_entry_is_the_forms_fields_without_the_token_or_a_credential() {
        let entry = payload(
            &[
                ("db", "admin"),
                (
                    "command",
                    r#"{"createUser": "ann", "pwd": "hunter2", "roles": []}"#,
                ),
            ],
            &["command"],
            "the-token",
        );
        assert!(!entry.contains("hunter2"), "{entry}");
        let entry = value(&entry);
        assert_eq!(entry["db"], "admin");
        assert_eq!(
            value(entry["command"].as_str().unwrap()),
            value(r#"{"createUser": "ann", "pwd": "<redacted>", "roles": []}"#)
        );
        // In the order given, and nothing else.
        let keys: Vec<&String> = entry.as_object().unwrap().keys().collect();
        assert_eq!(keys, ["db", "command"]);

        // The console's own token, typed into a field.
        let entry = payload(
            &[
                ("db", "the-token"),
                ("filter", r#"{"note": "t=the-token"}"#),
            ],
            &["filter"],
            "the-token",
        );
        assert!(!entry.contains("the-token"), "{entry}");
    }

    #[test]
    fn a_history_is_a_users_or_on_a_server_without_users_the_only_one() {
        assert_eq!(owner(None), "");
        let ann = Login {
            user: "ann".to_string(),
            db: "admin".to_string(),
        };
        assert_eq!(owner(Some(&ann)), "ann@admin");
    }
}
