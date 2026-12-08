//! `autoCompact`: WiredTiger 12's background compaction server, driven as
//! mongod 8.2 drives it (`WiredTigerKVEngine::autoCompact`).
//!
//! mongod's `autoCompact` only signals WiredTiger: one `WT_SESSION::compact`
//! with no object, `background=true,timeout=0` and its options to turn the
//! server on, `background=false` to turn it off. Which files it compacts,
//! when it pauses, how it is interrupted and the `background-compact`
//! statistics `serverStatus.wiredTiger` reports are WiredTiger's own.
//!
//! (Until RM-611 this module rebuilt WiredTiger 11.3's server over the
//! vendored 11.2, which had none. It could not interrupt a file part-way and
//! judged files by the bytes given back rather than rewritten: RM-317, gone
//! with it.)

use secantus_wt::Session;

use crate::Result;

/// How `autoCompact` ended, when it did not fail in the engine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutoCompactOutcome {
    /// Turned on or off, or already as asked.
    Done,
    /// On already, with another configuration (WiredTiger's
    /// `WT_BACKGROUND_COMPACT_ALREADY_RUNNING`; mongod: 23 AlreadyInitialized).
    AlreadyRunning,
    /// A store held in memory (mongod: 20 IllegalOperation, "autoCompact()
    /// cannot be executed for in-memory configurations").
    InMemory,
    /// The server has not yet taken up the previous change (`EBUSY`,
    /// "Background compact is busy processing a previous command", which
    /// mongod reports as 314 ObjectIsBusy). Carries the platform's text for
    /// `EBUSY`, which mongod's message quotes.
    Busy(String),
}

/// mongod 8.2's configuration for `autoCompact` (`WiredTigerKVEngine::
/// autoCompact`): `background=true,timeout=0`, then `free_space_target=<n>MB`
/// when the command gave one, the excluded tables as mongod names them (its
/// oplog's, `"table:<ident>.wt"`), and `run_once=true`; or
/// `background=false`.
pub(crate) fn config(
    enable: bool,
    run_once: bool,
    free_space_target_mb: Option<i64>,
    excluded: &[String],
) -> String {
    if !enable {
        return "background=false".to_string();
    }
    let mut config = "background=true,timeout=0".to_string();
    if let Some(mb) = free_space_target_mb {
        config.push_str(&format!(",free_space_target={mb}MB"));
    }
    if !excluded.is_empty() {
        config.push_str(",exclude=[");
        for table in excluded {
            config.push_str(&format!("\"{table}.wt\","));
        }
        config.push(']');
    }
    if run_once {
        config.push_str(",run_once=true");
    }
    config
}

/// Signal WiredTiger's background compaction server with `config`.
pub(crate) fn signal(session: &Session, config: &str) -> Result<AutoCompactOutcome> {
    match session.compact_background(config) {
        Ok(()) => Ok(AutoCompactOutcome::Done),
        Err(e) => {
            // Read before anything else is asked of the session.
            let why = session.rollback_reason();
            if why.is_some_and(|r| {
                r.sub_level == secantus_wt::sub_level::WT_BACKGROUND_COMPACT_ALREADY_RUNNING
            }) {
                return Ok(AutoCompactOutcome::AlreadyRunning);
            }
            if e.is_busy() {
                let text = std::io::Error::from_raw_os_error(16).to_string();
                let text = text.split(" (os error").next().unwrap_or(&text).to_string();
                return Ok(AutoCompactOutcome::Busy(text));
            }
            Err(e.into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::config;

    /// mongod 8.2.11's strings, as `WiredTigerKVEngine::autoCompact` builds
    /// them.
    #[test]
    fn the_configuration_is_mongods() {
        assert_eq!(config(false, true, Some(5), &[]), "background=false");
        assert_eq!(config(true, false, None, &[]), "background=true,timeout=0");
        assert_eq!(
            config(true, true, Some(5), &["table:collection-1".to_string()]),
            "background=true,timeout=0,free_space_target=5MB,\
             exclude=[\"table:collection-1.wt\",],run_once=true"
        );
    }
}
