//! `secantus-admin`: the admin console for a SecantusDB MongoDB server, and
//! the program that runs it, `secantus-mdb-admin` (`src/main.rs`;
//! `tasks/plan-rust-admin-ui.md`).
//!
//! A port of the Python console (`src/secantus/admin/`), page for page. The
//! console is a program of its own and a client of the server it
//! administers, as a driver is: no part of the server, and with no storage
//! access. (It was first built into `secantusd-mdb`, served on a second
//! port; it was made a separate binary on 2026-12-21, Joe's decision.) Every
//! page reaches the server through the [`Backend`] trait and the
//! [`Connection`]s it opens (run a command document against a database, get
//! the reply document), which [`wire`] implements over the MongoDB wire
//! protocol on TCP, with TLS when the server asks for it. The console has
//! no privileges of its own: a connection may do what the server's access
//! control allows whoever logged in on it.
//!
//! The layers, outermost first:
//!
//! * [`http`]: the listener, a thread for each connection (its own,
//!   synchronous), and the plain [`Request`] / [`Response`] values the rest
//!   is written against, so every page is testable without a socket.
//! * [`gate`]: the per-launch token and the check every request but
//!   `/healthz` and `/static/` passes.
//! * [`session`]: on a server with access control, the login (the server's
//!   own SCRAM, with [`scram`] as its client half) and the sessions of
//!   those who logged in, each with a connection of its own.
//! * [`App`]: gate, then login, then route, then the headers every reply
//!   carries.
//! * `pages`: one handler per route, over `client` (the commands a page
//!   runs), `pagination` (the collection browser's page tokens), `extjson`
//!   (a document as text, and back, without changing a type) and `render`
//!   (the templates, compiled in, auto-escaped).
//!
//! What is built so far is slices 1 to 9 of the plan: the pages that
//! browse the server; the writes on those pages (create, modify and
//! rename a collection; insert, edit and delete a document); a
//! collection's indexes and the plan of a query on it; and the query page
//! (`find`, `aggregate`, any command) with its history. A request that
//! changes anything carries the token where a browser does not put it by
//! itself (`Gate::allows_write`), and runs as whoever logged in.
//!
//! Slice 5 is the live feeds ([`feeds`]): the dashboard's figures and the
//! change stream viewer, each a `GET` answered with Server-Sent Events,
//! run as whoever asked for it on a connection of that user's.
//!
//! Slices 6 and 7 are the operations pages (what is running and which
//! cursors are open, with `killOp` and `killCursors`; the log, the oplog
//! and the profiler) and the users and roles of a database. Each is the
//! command a driver would run, as whoever logged in: the console adds no
//! privilege, and a password typed into it goes to the server in that
//! user's own `createUser` or `updateUser` and nowhere else.
//!
//! Slice 8 is maintenance (`fsync`, the two prunes, `validate`, `compact`,
//! dropping a database or a collection behind its typed name) and backup
//! (`secantusAdmin.backupArchive`, `restoreArchive`, `archiveBaseSnapshot`).
//! The backup commands take paths on the server's machine: the console
//! passes what was typed to the command and never opens, lists, reads or
//! writes a path itself (`pages/maint.rs`).
//!
//! Slice 9 is two reads of a collection, each a bounded `$sample` run as
//! whoever logged in: its schema (per field path, the BSON types seen and
//! in how many documents: `pages/schema.rs`) and a plot of the geometries
//! under a `2dsphere` or `2d` index (`pages/geo.rs`). The plot is an SVG
//! the server writes from numbers it parsed itself: no script, no tiles,
//! and no request to anywhere but the console.
//!
//! One thing is kept that is not a command of whoever logged in: the query
//! page's [`history`], which the console keeps in files of its own
//! ([`filehistory`], through [`Backend::history_record`]), with the
//! credentials blanked first. Nothing of it is written to the server.

mod app;
mod assets;
mod backend;
mod client;
mod extjson;
pub mod feeds;
pub mod filehistory;
mod format;
pub mod gate;
pub mod history;
pub mod http;
mod pages;
pub mod pagination;
mod render;
pub mod scram;
pub mod session;
pub mod wire;

pub use app::App;
pub use app::MOST_STREAMS;
pub use backend::{
    Backend, BackendError, Connection, Credential, HistoryEntry, ServerInfo, APP_NAME, UNANSWERED,
};
pub use http::{AdminOptions, AdminServer, Answer, Event, Feed, Request, Response, Step};

/// The crate's version: the Rust MongoDB server's lockstep line.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
