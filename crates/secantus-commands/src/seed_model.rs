//! How many absl per-table seeds mongod's connection thread draws around a
//! command (RM-721).
//!
//! absl hands every table a 16-bit seed from one thread-local counter
//! (`NextSeed`, stepping by `0xad53`), and an upsert's field order is the
//! iteration order of a table seeded from it, so the order depends on how
//! many OTHER tables the thread allocated since. Measured on mongod 8.2.11
//! (macOS arm64, 2026-12-10), by reading that counter on the connection
//! thread at every reply and dividing the step by `0xad53`: an upsert that
//! inserts draws four, its equality table the fourth; one that matches, a
//! non-upserting update and a delete draw two; an aggregate three; a
//! `findAndModify` four; a `find` with no filter, `ping`, `hello`, `count`
//! and `distinct` none; a `find` by its filter, projection and limit
//! (`find_total`). `secantus_core::absl_hash` reproduces the order
//! from the counter bit for bit (383 of 383 upserts, the table seed the
//! command's last draw).
//!
//! Not modelled, and named so: every command not listed here is
//! counted as drawing none, and mongod now and then draws one more during
//! an update (about 1 in 25 in a warm connection, more in its first
//! operations; not slow-op logging: it persists with `slowms` raised).

use bson::Document;

/// The draws mongod makes ahead of the first table this command allocates:
/// an update or a `findAndModify` takes its equality table last of four.
fn lead(request: &Document) -> u32 {
    match super::command_name(request) {
        "update" | "findAndModify" | "findandmodify" => 3,
        _ => 0,
    }
}

/// The draws the whole command makes, given its reply.
fn total(request: &Document, reply: &Document) -> u32 {
    match super::command_name(request) {
        "update" if reply.contains_key("upserted") => 4,
        "update" | "delete" => 2,
        "aggregate" => 3,
        "findAndModify" | "findandmodify" => 4,
        "find" => find_total(request),
        _ => 0,
    }
}

/// A `find` draws one per top-level field its filter names, then two more
/// if it has a projection or, with none, one more if it has a limit
/// (measured on collections of 5 and 400 documents: `{}` 0, 1 with a
/// limit, 2 with a projection; `{i: 3}` 1, 2, 3; `{i: 3, x: 1}` 2, 3, 4;
/// an operator's value, `{i: {$gt: 3}}`, counts as its field). A filter key
/// that is itself an operator (`$and`, `$or`) is unmeasured and counts none.
fn find_total(request: &Document) -> u32 {
    let fields = match request.get_document("filter") {
        Ok(f) => f.keys().filter(|k| !k.starts_with('$')).count() as u32,
        Err(_) => 0,
    };
    let limited = request.get("limit").is_some_and(|l| match l {
        bson::Bson::Int32(n) => *n != 0,
        bson::Bson::Int64(n) => *n != 0,
        bson::Bson::Double(n) => *n != 0.0,
        _ => false,
    });
    let projected = request.get_document("projection").is_ok();
    fields + if projected { 2 } else { u32::from(limited) }
}

/// Starts `request` on this connection thread.
pub fn begin(request: &Document) {
    secantus_core::absl_hash::begin_command(lead(request));
}

/// Ends it: the thread's counter steps on to where mongod's would be.
pub fn end(request: &Document, reply: &Document) {
    secantus_core::absl_hash::end_command(total(request, reply));
}
