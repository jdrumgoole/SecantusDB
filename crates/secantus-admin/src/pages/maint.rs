//! Maintenance (`routers/maintenance.py`) and backup (`routers/backup.py`).
//!
//! Every control is one command of whoever is logged in, and nothing else:
//! `fsync`, `secantusAdmin.pruneOplog`, `secantusAdmin.pruneTtl`,
//! `validate`, `compact`, `dropDatabase` and `drop` on the maintenance
//! page; `secantusAdmin.backupArchive`, `secantusAdmin.restoreArchive` and
//! `secantusAdmin.archiveBaseSnapshot` on the backup page. A user the
//! server does not allow one is shown the server's refusal.
//!
//! **Paths.** The backup commands take paths on the machine the server
//! runs on. The console passes what was typed to the command, as it was
//! typed, and does nothing else with it: no code here opens, lists, reads
//! or writes a path, checks that one exists or rewrites one. Which paths
//! may be read or written is the server's decision, made for the user who
//! runs the command. A path is text when it is shown, and the pages never
//! make a shell command out of one.
//!
//! **What is not here**, because the server has no command for it:
//!
//! * A restore to a point in time. There is no
//!   `secantusAdmin.restoreToTimestamp`; recovery is the `secantusd-mdb
//!   restore` subcommand, run against a source no server has open. The
//!   page says so and shows the command.
//! * A restore into the store this server is serving. `restoreArchive`
//!   extracts into a directory a new server is then started on.
//! * `mongodump` / `mongorestore`, which the Python console ran as
//!   programs on its own machine, and the list of the backups in a
//!   directory, which it read from its own file system.
//!
//! **Commands that take long.** A backup, an extraction, a `validate` or a
//! `compact` lasts as long as the server takes. The request that asked
//! waits for the reply (the listener gives a request its own thread and
//! puts no limit on how long its answer takes), and the command runs on a
//! connection of its own ([`Connection::another`]: the same user, the same
//! roles), so the pages of the session it belongs to, which take turns on
//! the session's connection, do not wait behind it. If the browser goes
//! away the command still runs to its end in the server, as it would for
//! a driver that stopped listening.

use super::writes::{field, see_other, write_refusal};
use super::*;
use crate::extjson;
use crate::render::encode_segment;

/// The longest path a form may carry, in bytes: more than any file system
/// here takes, and little enough that the address the browser is sent to
/// afterwards, which says what was written where, stays one the listener
/// reads.
const LONGEST_PATH: usize = 4096;

/// A plain form's success: the page again, by a `GET`, with what happened.
fn done(page: &str, notice: &str) -> Response {
    see_other(&format!("/{page}?notice={}", encode_segment(notice)))
}

/// A modal's success: htmx sends the browser to the page's address (never
/// a reload of the page it is on, which may be the reply to a form).
fn sent_to(page: &str, notice: &str) -> Response {
    Response::html(200, String::new()).with_header(
        "HX-Redirect",
        &format!("/{page}?notice={}", encode_segment(notice)),
    )
}

/// A form's field as it was typed, if it is one the console will pass on.
fn path_field<'a>(form: &'a [(String, String)], name: &str, what: &str) -> Result<&'a str, String> {
    let path = field(form, name);
    if path.len() > LONGEST_PATH {
        return Err(format!("{what} is longer than {LONGEST_PATH} bytes."));
    }
    Ok(path)
}

/// A count of a reply, with its noun.
fn counted(n: i64, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

impl Pages {
    // ---- maintenance ------------------------------------------------------

    fn maintenance_rendered(
        &self,
        visit: &Visit,
        refused: Option<(u16, String)>,
        notice: Option<&str>,
        form: &[(String, String)],
        result: Option<Value>,
    ) -> Result<Response, PageError> {
        let mut status = 200;
        let mut errors: Vec<String> = Vec::new();
        // What the page lists to drop: the databases the server lists for
        // this user.
        let (databases, databases_error) = match client::list_databases(visit.conn) {
            Ok(databases) => (
                databases
                    .iter()
                    .map(|db| {
                        json!({
                            "name": db.get_str("name").unwrap_or_default(),
                            "size": crate::format::humanize_bytes(
                                client::as_i64(db.get("sizeOnDisk")) as f64
                            ),
                        })
                    })
                    .collect::<Vec<_>>(),
                None,
            ),
            Err(e) => {
                let (refused, message) = refusal(e)?;
                log::warn!("admin console: listDatabases was refused: {message:?}");
                status = refused;
                (Vec::new(), Some(message))
            }
        };
        if let Some((refused, message)) = refused {
            status = refused;
            errors.push(message);
        }
        self.page(
            visit,
            status,
            "pages/maintenance.html",
            "Maintenance",
            "maintenance",
            json!({
                "databases": databases,
                "databases_error": databases_error,
                "errors": errors,
                "notice": notice.filter(|notice| !notice.is_empty()),
                "form": {
                    "db": field(form, "db"),
                    "coll": field(form, "coll"),
                    "force": !field(form, "force").is_empty(),
                },
                "result": result,
            }),
        )
    }

    /// `GET /maintenance`.
    pub(super) fn maintenance_page(
        &self,
        visit: &Visit,
        request: &Request,
    ) -> Result<Response, PageError> {
        self.maintenance_rendered(visit, None, request.query("notice"), &[], None)
    }

    /// `POST /maintenance/fsync`, `/maintenance/prune-oplog` and
    /// `/maintenance/prune-ttl`: the one command each is, with no
    /// arguments.
    pub(super) fn maintenance_action(
        &self,
        visit: &Visit,
        action: &str,
    ) -> Result<Response, PageError> {
        let conn = visit.conn.another();
        let (command, outcome) = match action {
            "fsync" => (
                "fsync",
                client::fsync(&*conn)
                    .map(|files| format!("Checkpoint taken: fsync answered numFiles {files}.")),
            ),
            "prune-oplog" => (
                "secantusAdmin.pruneOplog",
                client::prune(&*conn, "secantusAdmin.pruneOplog")
                    .map(|n| format!("Pruned {} from the oplog.", counted(n, "entry", "entries"))),
            ),
            _ => (
                "secantusAdmin.pruneTtl",
                client::prune(&*conn, "secantusAdmin.pruneTtl").map(|n| {
                    format!(
                        "Deleted {}.",
                        counted(n, "expired document", "expired documents")
                    )
                }),
            ),
        };
        match outcome {
            Ok(notice) => {
                log::info!("admin console: {command} run");
                Ok(done("maintenance", &notice))
            }
            Err(e) => {
                let (status, message) = write_refusal(e)?;
                log::warn!("admin console: {command} was refused: {message:?}");
                self.maintenance_rendered(visit, Some((status, message)), None, &[], None)
            }
        }
    }

    /// `POST /maintenance/validate` and `/maintenance/compact`: the command
    /// on the form's collection, and the server's reply on the page.
    pub(super) fn collection_tool(
        &self,
        visit: &Visit,
        tool: &str,
        form: &[(String, String)],
    ) -> Result<Response, PageError> {
        let (db, coll) = (field(form, "db"), field(form, "coll"));
        if db.is_empty() || coll.is_empty() {
            return self.maintenance_rendered(
                visit,
                Some((400, "A database and a collection are required.".to_string())),
                None,
                form,
                None,
            );
        }
        let command = if tool == "compact" {
            "compact"
        } else {
            "validate"
        };
        let force = command == "compact" && !field(form, "force").is_empty();
        let conn = visit.conn.another();
        match client::collection_tool(&*conn, db, coll, command, force) {
            Ok(reply) => {
                log::info!("admin console: {command} of {db:?}.{coll:?} run");
                let valid = match (command, reply.get("valid")) {
                    ("validate", Some(Bson::Boolean(true))) => Some("yes"),
                    ("validate", Some(Bson::Boolean(false))) => Some("no"),
                    _ => None,
                };
                let result = json!({
                    "command": command,
                    "ns": format!("{db}.{coll}"),
                    "valid": valid,
                    "json": extjson::canonical_pretty(&reply).map_err(PageError::internal)?,
                });
                self.maintenance_rendered(visit, None, None, form, Some(result))
            }
            Err(e) => {
                let (status, message) = write_refusal(e)?;
                log::warn!("admin console: {command} of {db:?}.{coll:?} was refused: {message:?}");
                self.maintenance_rendered(visit, Some((status, message)), None, form, None)
            }
        }
    }

    /// `GET /maintenance/databases/{db}/drop-confirm`: the modal that asks
    /// for the name to be typed.
    pub(super) fn drop_database_confirm(&self, db: &str) -> Result<Response, PageError> {
        self.fragment(
            200,
            "partials/maintenance_drop_db_modal.html",
            &json!({"db_name": db}),
        )
    }

    /// `DELETE /maintenance/databases/{db}`: `dropDatabase`.
    pub(super) fn drop_database(&self, visit: &Visit, db: &str) -> Result<Response, PageError> {
        match client::drop_database(visit.conn, db) {
            Ok(()) => {
                log::info!("admin console: dropDatabase of {db:?} run");
                // The server answers `ok` and nothing more, whether there
                // was such a database or not: the page says what was run,
                // not that something was there to drop.
                Ok(sent_to(
                    "maintenance",
                    &format!("dropDatabase run on {db}: the server answered ok."),
                ))
            }
            Err(e) => {
                let (status, message) = write_refusal(e)?;
                log::warn!("admin console: dropping the database {db:?} was refused: {message:?}");
                Ok(self.error_modal(&PageError {
                    status,
                    summary: message,
                    detail: None,
                }))
            }
        }
    }

    /// `GET /maintenance/drop-collection?db=&coll=`: the modal for the
    /// collection the form named.
    pub(super) fn drop_collection_confirm(&self, request: &Request) -> Result<Response, PageError> {
        let db = request.query("db").unwrap_or_default();
        let coll = request.query("coll").unwrap_or_default();
        if db.is_empty() || coll.is_empty() {
            return Err(PageError {
                status: 400,
                summary: "A database and a collection are required.".to_string(),
                detail: None,
            });
        }
        self.fragment(
            200,
            "partials/maintenance_drop_coll_modal.html",
            &json!({"db_name": db, "coll_name": coll}),
        )
    }

    /// `DELETE /maintenance/collections/{db}/{coll}`: `drop`.
    pub(super) fn drop_collection(
        &self,
        visit: &Visit,
        db: &str,
        coll: &str,
    ) -> Result<Response, PageError> {
        match client::drop_collection(visit.conn, db, coll) {
            Ok(dropped) => {
                log::info!("admin console: drop of {db:?}.{coll:?} run (dropped: {dropped})");
                let notice = if dropped {
                    format!("Dropped collection {db}.{coll}.")
                } else {
                    format!(
                        "There was no collection {db}.{coll} to drop: the server dropped nothing."
                    )
                };
                Ok(sent_to("maintenance", &notice))
            }
            Err(e) => {
                let (status, message) = write_refusal(e)?;
                log::warn!(
                    "admin console: dropping the collection {db:?}.{coll:?} was refused: \
                     {message:?}"
                );
                Ok(self.error_modal(&PageError {
                    status,
                    summary: message,
                    detail: None,
                }))
            }
        }
    }

    // ---- backup -----------------------------------------------------------

    fn backup_rendered(
        &self,
        visit: &Visit,
        refused: Option<(u16, String)>,
        notice: Option<&str>,
        form: &[(String, String)],
    ) -> Result<Response, PageError> {
        let (status, errors) = match refused {
            Some((status, message)) => (status, vec![message]),
            None => (200, Vec::new()),
        };
        self.page(
            visit,
            status,
            "pages/backup.html",
            "Backup",
            "backup",
            json!({
                "errors": errors,
                "notice": notice.filter(|notice| !notice.is_empty()),
                // What was typed, for a form that was refused. (The
                // directory typed again to confirm is typed again.)
                "form": {
                    "output_path": field(form, "output_path"),
                    "archive_path": field(form, "archive_path"),
                    "target_dir": field(form, "target_dir"),
                    "allow_existing": !field(form, "allow_existing").is_empty(),
                    "archive_dir": field(form, "archive_dir"),
                },
            }),
        )
    }

    /// `GET /backup`: the forms. It asks the server nothing.
    pub(super) fn backup_page(
        &self,
        visit: &Visit,
        request: &Request,
    ) -> Result<Response, PageError> {
        self.backup_rendered(visit, None, request.query("notice"), &[])
    }

    fn backup_refused(
        &self,
        visit: &Visit,
        what: &str,
        error: ClientError,
        form: &[(String, String)],
    ) -> Result<Response, PageError> {
        let (status, message) = write_refusal(error)?;
        log::warn!("admin console: {what} was refused: {message:?}");
        self.backup_rendered(visit, Some((status, message)), None, form)
    }

    /// `POST /backup/archive`: `secantusAdmin.backupArchive` to the path
    /// the form names.
    pub(super) fn backup_archive(
        &self,
        visit: &Visit,
        form: &[(String, String)],
    ) -> Result<Response, PageError> {
        let path = match path_field(form, "output_path", "The archive's path") {
            Ok(path) => path,
            Err(why) => return self.backup_rendered(visit, Some((400, why)), None, form),
        };
        let conn = visit.conn.another();
        match client::backup_archive(&*conn, path) {
            Ok((written, bytes)) => {
                log::info!("admin console: a backup archive written to {written:?}");
                Ok(done(
                    "backup",
                    &format!(
                        "Backup archive written to {written} ({}, {bytes} bytes).",
                        crate::format::humanize_bytes(bytes as f64)
                    ),
                ))
            }
            Err(e) => self.backup_refused(visit, "secantusAdmin.backupArchive", e, form),
        }
    }

    /// `POST /backup/restore-archive`: `secantusAdmin.restoreArchive`, an
    /// archive extracted into a directory. Extracting over a directory
    /// that is not empty overwrites files: it is asked for with the box
    /// and by typing the directory a second time.
    pub(super) fn restore_archive(
        &self,
        visit: &Visit,
        form: &[(String, String)],
    ) -> Result<Response, PageError> {
        let paths = path_field(form, "archive_path", "The archive's path").and_then(|archive| {
            path_field(form, "target_dir", "The directory").map(|target| (archive, target))
        });
        let (archive, target) = match paths {
            Ok(paths) => paths,
            Err(why) => return self.backup_rendered(visit, Some((400, why)), None, form),
        };
        let allow_existing = !field(form, "allow_existing").is_empty();
        if allow_existing && field(form, "confirm_target") != target {
            return self.backup_rendered(
                visit,
                Some((
                    400,
                    "To extract over a directory that is not empty, type the directory a second \
                     time, exactly as above. Nothing was extracted."
                        .to_string(),
                )),
                None,
                form,
            );
        }
        let conn = visit.conn.another();
        match client::restore_archive(&*conn, archive, target, allow_existing) {
            Ok(extracted) => {
                log::info!(
                    "admin console: the archive {:?} extracted into {:?}",
                    extracted.archive,
                    extracted.target_dir
                );
                Ok(done(
                    "backup",
                    &format!(
                        "Extracted {} from {} into {}. This server is unchanged: to serve what \
                         was extracted, start a server with --storage-path set to that directory.",
                        counted(extracted.files, "file", "files"),
                        extracted.archive,
                        extracted.target_dir,
                    ),
                ))
            }
            Err(e) => self.backup_refused(visit, "secantusAdmin.restoreArchive", e, form),
        }
    }

    /// `POST /backup/base-snapshot`: `secantusAdmin.archiveBaseSnapshot`
    /// into the directory the form names.
    pub(super) fn base_snapshot(
        &self,
        visit: &Visit,
        form: &[(String, String)],
    ) -> Result<Response, PageError> {
        let dir = match path_field(form, "archive_dir", "The archive directory") {
            Ok(dir) => dir,
            Err(why) => return self.backup_rendered(visit, Some((400, why)), None, form),
        };
        let conn = visit.conn.another();
        match client::archive_base_snapshot(&*conn, dir) {
            Ok((written, bytes)) => {
                log::info!("admin console: a base snapshot written to {written:?}");
                Ok(done(
                    "backup",
                    &format!(
                        "Base snapshot written to {written} ({}, {bytes} bytes).",
                        crate::format::humanize_bytes(bytes as f64)
                    ),
                ))
            }
            Err(e) => self.backup_refused(visit, "secantusAdmin.archiveBaseSnapshot", e, form),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn form(fields: &[(&str, &str)]) -> Vec<(String, String)> {
        fields
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn a_path_is_passed_on_as_it_was_typed_or_refused_for_its_length() {
        let typed = "  ../a b/'q'\\x<y>\u{0}\n ";
        let fields = form(&[("output_path", typed)]);
        assert_eq!(path_field(&fields, "output_path", "The path"), Ok(typed));
        assert_eq!(path_field(&fields, "missing", "The path"), Ok(""));
        let long = "p".repeat(LONGEST_PATH);
        let fields = form(&[("output_path", &long)]);
        assert_eq!(
            path_field(&fields, "output_path", "The path"),
            Ok(long.as_str())
        );
        let longer = "p".repeat(LONGEST_PATH + 1);
        let fields = form(&[("output_path", &longer)]);
        assert_eq!(
            path_field(&fields, "output_path", "The path"),
            Err("The path is longer than 4096 bytes.".to_string())
        );
    }

    #[test]
    fn where_the_browser_is_sent_holds_the_notice_as_one_encoded_value() {
        let notice = "Dropped database a&b=c\r\nSet-Cookie: x #?";
        let plain = done("maintenance", notice);
        assert_eq!(plain.status, 303);
        let location = plain.header("Location").unwrap();
        assert!(location.starts_with("/maintenance?notice=Dropped%20database%20a%26b%3Dc%0D%0A"));
        assert!(location.is_ascii() && !location.contains(['\r', '\n', ' ', '&', '#']));
        let modal = sent_to("maintenance", notice);
        assert_eq!(modal.status, 200);
        assert_eq!(modal.header("HX-Redirect"), Some(location));
        assert_eq!(modal.header("HX-Refresh"), None);
    }

    #[test]
    fn a_count_agrees_with_its_noun() {
        assert_eq!(counted(0, "entry", "entries"), "0 entries");
        assert_eq!(counted(1, "entry", "entries"), "1 entry");
        assert_eq!(counted(2, "file", "files"), "2 files");
    }
}
