//! Which messages below ERROR reach the client: `client_min_messages`.
//!
//! PostgreSQL decides in `errstart` (elog.c `should_output_to_client`), at
//! the moment a message is raised: it goes to the client when its level is
//! at or above `client_min_messages`, and an INFO always does. So the value
//! in force at the raise is the one that counts -- a function's own `SET
//! client_min_messages = warning` withholds the notices raised inside it,
//! and a DO block that changes the setting part-way sends what it raised
//! before. Every notice this server queues for the client goes through
//! [`PgHandler::queue_notice`], which makes that decision there and then.

use super::*;

/// elog.h's message levels.
pub(crate) const DEBUG5: i32 = 10;
const DEBUG4: i32 = 11;
const DEBUG3: i32 = 12;
pub(crate) const DEBUG2: i32 = 13;
pub(crate) const DEBUG1: i32 = 14;
const LOG: i32 = 15;
const INFO: i32 = 17;
const NOTICE: i32 = 18;
const WARNING: i32 = 19;
const ERROR: i32 = 21;

/// The level a `client_min_messages` value names (`client_message_level_options`
/// in guc.c; `debug` is stored as `debug2`). An unknown value -- none can be
/// stored -- reads as the default, `notice`.
fn min_level(value: &str) -> i32 {
    match value {
        "debug5" => DEBUG5,
        "debug4" => DEBUG4,
        "debug3" => DEBUG3,
        "debug2" | "debug" => DEBUG2,
        "debug1" => DEBUG1,
        "log" => LOG,
        "info" => INFO,
        "warning" => WARNING,
        "error" => ERROR,
        _ => NOTICE,
    }
}

/// The level of a message by its severity. A DEBUG one is a `RAISE DEBUG`,
/// which PL/pgSQL raises at DEBUG1: the server's own, at the other DEBUG
/// levels, go through [`PgHandler::debug`].
fn message_level(severity: &str) -> i32 {
    match severity {
        "DEBUG" => DEBUG1,
        "LOG" => LOG,
        "INFO" => INFO,
        "NOTICE" => NOTICE,
        "WARNING" => WARNING,
        _ => ERROR,
    }
}

/// `should_output_to_client`, for a session past authentication.
fn reaches_client(severity: &str, client_min_messages: &str) -> bool {
    level_reaches_client(message_level(severity), client_min_messages)
}

pub(crate) fn level_reaches_client(level: i32, client_min_messages: &str) -> bool {
    level == INFO || level >= min_level(client_min_messages)
}

impl PgHandler {
    /// Queue a message below ERROR for the client of the statement in
    /// flight, unless `client_min_messages` withholds it now. Answers
    /// whether it was queued.
    pub(crate) fn queue_notice(&self, info: ErrorInfo) -> bool {
        if !self.notice_reaches_client(&info.severity) {
            return false;
        }
        self.push_notice(info);
        true
    }

    fn push_notice(&self, info: ErrorInfo) {
        self.pending_notices
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(info);
    }

    /// Queue one of the server's own DEBUG messages (`errmsg_internal`),
    /// raised at `level`, unless `client_min_messages` withholds it now.
    pub(crate) fn debug(&self, level: i32, message: String) {
        if self.debug_reaches_client(level) {
            self.push_notice(ErrorInfo::new("DEBUG".into(), "00000".into(), message));
        }
    }

    /// The messages queued and not yet sent.
    pub(crate) fn take_notices(&self) -> Vec<ErrorInfo> {
        std::mem::take(
            &mut *self
                .pending_notices
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
        )
    }

    /// Queue a DEBUG message whose level the caller has judged.
    pub(crate) fn debug_sent(&self, message: String) {
        self.push_notice(ErrorInfo::new("DEBUG".into(), "00000".into(), message));
    }

    /// `client_min_messages` now.
    pub(crate) fn client_min_messages(&self) -> String {
        self.with_client_min_messages(str::to_string)
    }

    /// `RangeVarGetRelidExtended`'s report of a relation it was asked for
    /// with `missing_ok`: DEBUG1, under the error's own SQLSTATE. Whoever
    /// asked then raises the error, skips the name, or answers NULL
    /// (`to_regclass`). `name` is the name as written, its schema included.
    pub(crate) fn debug_relation_missing(&self, name: &str, position: Option<String>) {
        if !self.debug_reaches_client(DEBUG1) {
            return;
        }
        let mut info = ErrorInfo::new(
            "DEBUG".into(),
            "42P01".into(),
            format!("relation \"{name}\" does not exist"),
        );
        info.position = position;
        self.push_notice(info);
    }

    /// The same report for a statement that failed on a relation its query
    /// names: `parserOpenTable` opens each with `missing_ok` and raises the
    /// error itself, at the name, so the report carries the error's
    /// position. A `regclass` literal (`nextval('nosuch')`) is looked up
    /// without `missing_ok` and reports nothing; its position is the
    /// literal's quote.
    ///
    /// Not reported: a statement a PL/pgSQL block or function runs, whose
    /// report carries the statement as its internal query, with the
    /// CONTEXT of the block (RP-1420's remainder).
    pub(crate) fn debug_parser_relation_missing(&self, e: &PgWireError, sql: &str) {
        let PgWireError::UserError(info) = e else {
            return;
        };
        if !self
            .pl_frames
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty()
        {
            return;
        }
        if info.code != "42P01" || !self.debug_reaches_client(DEBUG1) {
            return;
        }
        let Some(at) = info
            .position
            .as_deref()
            .and_then(|p| p.parse::<usize>().ok())
        else {
            return;
        };
        let Some(name) = info
            .message
            .strip_prefix("relation \"")
            .and_then(|m| m.strip_suffix("\" does not exist"))
        else {
            return;
        };
        if sql.chars().nth(at.saturating_sub(1)) == Some('\'') {
            return;
        }
        self.debug_relation_missing(name, info.position.clone());
    }

    /// Would a DEBUG message raised at `level` reach the client now? Asked
    /// first where building the message costs something.
    pub(crate) fn debug_reaches_client(&self, level: i32) -> bool {
        self.with_client_min_messages(|min| level_reaches_client(level, min))
    }

    /// Would a message of this severity reach the client now?
    pub(crate) fn notice_reaches_client(&self, severity: &str) -> bool {
        self.with_client_min_messages(|min| reaches_client(severity, min))
    }

    fn with_client_min_messages<T>(&self, f: impl FnOnce(&str) -> T) -> T {
        let settings = self.settings.lock().unwrap_or_else(|e| e.into_inner());
        f(settings
            .get("client_min_messages")
            .map(String::as_str)
            .unwrap_or("notice"))
    }
}

#[cfg(test)]
mod tests {
    use super::{level_reaches_client, reaches_client, DEBUG2, DEBUG5};

    #[test]
    fn a_message_reaches_the_client_at_or_above_the_minimum() {
        // The default sends NOTICE and up, never DEBUG or LOG.
        assert!(reaches_client("NOTICE", "notice"));
        assert!(reaches_client("WARNING", "notice"));
        assert!(!reaches_client("LOG", "notice"));
        assert!(!reaches_client("DEBUG", "notice"));
        // `warning` withholds a NOTICE; `error` a WARNING too.
        assert!(!reaches_client("NOTICE", "warning"));
        assert!(reaches_client("WARNING", "warning"));
        assert!(!reaches_client("WARNING", "error"));
        // LOG sits below NOTICE for the client; a RAISE DEBUG is DEBUG1.
        assert!(reaches_client("LOG", "log"));
        assert!(!reaches_client("DEBUG", "log"));
        assert!(reaches_client("DEBUG", "debug1"));
        assert!(reaches_client("DEBUG", "debug5"));
        // `debug` is stored as `debug2`, below DEBUG1.
        assert!(reaches_client("DEBUG", "debug2"));
        assert!(!reaches_client("LOG", "warning"));
    }

    #[test]
    fn a_debug_message_has_its_own_level() {
        assert!(level_reaches_client(DEBUG5, "debug5"));
        assert!(!level_reaches_client(DEBUG5, "debug4"));
        assert!(level_reaches_client(DEBUG2, "debug"));
        assert!(!level_reaches_client(DEBUG2, "debug1"));
    }

    #[test]
    fn an_info_always_reaches_the_client() {
        for min in ["debug5", "log", "notice", "warning", "error"] {
            assert!(reaches_client("INFO", min), "{min}");
        }
        // `info` itself (a hidden spelling) withholds LOG and sends NOTICE.
        assert!(!reaches_client("LOG", "info"));
        assert!(reaches_client("NOTICE", "info"));
    }
}
