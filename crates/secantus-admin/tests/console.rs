//! The console over a fake [`Backend`]: the gate, the routes, what a hostile
//! name looks like on a page, and what a failure looks like.
//!
//! The fake answers the handful of commands the pages run from documents it
//! holds in memory. It is a test double of the `Backend` seam only: the
//! pages over a real server are `tests/test_rust_admin_console.py`, which
//! starts `secantus-mdb-admin` pointed at a `secantusd-mdb`, and
//! `secantus-server`'s `tests/admin.rs`.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::time::{Duration, Instant};

use bson::{doc, Bson, Document};
use secantus_admin::feeds::FEED_COMMENT;
use secantus_admin::{
    AdminOptions, AdminServer, Answer, App, Backend, BackendError, Connection, Event, Feed,
    HistoryEntry, Request, Response, ServerInfo, Step, APP_NAME, MOST_STREAMS,
};
use secantus_auth::{ScramState, StoredCredentials};

const TOKEN: &str = "test-token";

/// What the fake does instead of answering a command.
#[derive(Clone)]
enum Fault {
    /// Answer `ok: 0` with this message.
    Refuse(&'static str),
    /// Have no reply at all.
    Unreachable(&'static str),
    Panic,
}

#[derive(Default)]
struct Fake {
    /// `(db, collection)` to its documents.
    data: Mutex<BTreeMap<(String, String), Vec<Document>>>,
    /// Command name to what goes wrong when it is run.
    faults: Mutex<BTreeMap<String, Fault>>,
    /// Open cursors: id to the documents not yet returned.
    cursors: Mutex<BTreeMap<i64, Vec<Document>>>,
    /// Every command run, in order.
    seen: Mutex<Vec<(String, Document)>>,
    /// Whether the fake has access control, as a server started with
    /// `--auth` has: then it has `users`, checks a login with the real
    /// SCRAM server side (`secantus_auth`), and refuses a command its
    /// connection's user may not run.
    auth: bool,
    /// `(authentication database, user)` to the user.
    users: Mutex<BTreeMap<(String, String), User>>,
    /// How many connections were opened.
    connections: Mutex<usize>,
    /// A document another client writes just before the next `update` is
    /// applied, in place of the one with its `_id`: a change that lands
    /// between the console's read and its write.
    meanwhile: Mutex<Option<Document>>,
    /// `(db, collection)` to its indexes beyond `_id_`.
    indexes: Mutex<BTreeMap<(String, String), Vec<Document>>>,
    /// The query history, oldest first: whose, and the entry.
    history: Mutex<Vec<(String, HistoryEntry)>>,
    /// Whether the history's store fails.
    history_down: Mutex<bool>,
    /// A `hold` command waits here until it is let go, and says when it
    /// has started waiting.
    hold: (Mutex<(bool, bool)>, Condvar),
    /// The change streams that are open: their cursors' ids.
    watching: Mutex<Vec<i64>>,
    /// The change events the next `getMore` of a change stream returns.
    changes: Mutex<Vec<Document>>,
    /// Whether the next `getMore` of a change stream closes it (cursor 0),
    /// as the server does after an `invalidate`.
    closing: Mutex<bool>,
    /// Whether every `getMore` of a change stream returns one large event
    /// at once: a stream faster than any client.
    flood: Mutex<bool>,
    /// What `currentOp` lists.
    ops: Mutex<Vec<Document>>,
    /// The rows `$currentOp` adds when asked for the idle cursors.
    idle_cursors: Mutex<Vec<Document>>,
    /// The log's lines, oldest first.
    log: Mutex<Vec<String>>,
    /// Each database's profiling level, and the server's `slowms` and
    /// `sampleRate`.
    profiling: Mutex<(BTreeMap<String, i32>, i64, f64)>,
    /// `(database, role)` to a role someone made.
    roles: Mutex<BTreeMap<(String, String), Document>>,
    /// What the two pruning commands answer: oplog entries, TTL documents.
    pruned: Mutex<(i64, i64)>,
    /// The fake server's own file system, as far as the backup commands
    /// wrote it: a path to what is there (`archive` or `store`).
    files: Mutex<BTreeMap<String, String>>,
    /// A command that waits at `hold`, as `hold` does, before it is
    /// answered: one that takes as long as the test says.
    slow: Mutex<Option<String>>,
    /// This fake, for the connections it opens.
    me: Weak<Fake>,
}

struct User {
    credentials: StoredCredentials,
    /// What the user was granted, as `usersInfo` lists it.
    roles: Vec<Bson>,
    /// The databases the user may read; `None` is all of them, and the
    /// server's status besides (`root`).
    reads: Option<Vec<String>>,
}

/// One connection to the fake: who logged in on it, and the SCRAM
/// conversation in progress.
struct FakeConnection {
    fake: Arc<Fake>,
    scram: Mutex<Option<ScramState>>,
    user: Mutex<Option<(String, String)>>,
    /// A connection's commands take turns, as a socket's do.
    turn: Mutex<()>,
}

fn unauthorized(message: String) -> Document {
    doc! {"ok": 0.0, "errmsg": message, "code": 13, "codeName": "Unauthorized"}
}

fn payload(command: &Document) -> Vec<u8> {
    match command.get("payload") {
        Some(Bson::Binary(payload)) => payload.bytes.clone(),
        other => panic!("a SASL payload is binary: {other:?}"),
    }
}

fn sasl_reply(payload: Vec<u8>, done: bool) -> Document {
    doc! {
        "conversationId": 1,
        "done": done,
        "payload": Bson::Binary(bson::Binary {
            subtype: bson::spec::BinarySubtype::Generic,
            bytes: payload,
        }),
        "ok": 1.0,
    }
}

impl Connection for FakeConnection {
    fn run_command(&self, db: &str, command: &Document) -> Result<Document, BackendError> {
        // (A command that panicked, as one test has it do, had its turn.)
        let _turn = self.turn.lock().unwrap_or_else(|e| e.into_inner());
        let name = command
            .keys()
            .next()
            .expect("a command has a name")
            .as_str();
        let failed = || {
            doc! {"ok": 0.0, "errmsg": "Authentication failed.", "code": 18,
            "codeName": "AuthenticationFailed"}
        };
        if name.starts_with("sasl") {
            self.fake.saw(command);
        }
        match name {
            "saslStart" => {
                assert_eq!(command.get_str("mechanism"), Ok("SCRAM-SHA-256"));
                let payload = payload(command);
                let user = secantus_auth::peek_username(&payload).unwrap_or_default();
                let users = self.fake.users.lock().unwrap();
                // As mongod: no such user fails at the first step.
                let Some(known) = users.get(&(db.to_string(), user)) else {
                    return Ok(failed());
                };
                let (server_first, state) =
                    secantus_auth::begin_scram(1, db, &payload, Some(known.credentials.clone()))
                        .expect("a well-formed client-first message");
                *self.scram.lock().unwrap() = Some(state);
                return Ok(sasl_reply(server_first, false));
            }
            "saslContinue" => {
                let mut state = self
                    .scram
                    .lock()
                    .unwrap()
                    .take()
                    .expect("a saslStart first");
                return Ok(
                    match secantus_auth::continue_scram(&mut state, &payload(command)) {
                        Ok(server_final) => {
                            *self.user.lock().unwrap() = Some((state.db_name, state.username));
                            sasl_reply(server_final, true)
                        }
                        Err(_) => failed(),
                    },
                );
            }
            _ => {}
        }
        if !self.fake.auth || name == "ping" || name == "buildInfo" {
            return self.fake.answer(db, command, None);
        }
        let Some(who) = self.user.lock().unwrap().clone() else {
            self.fake.saw(command);
            return Ok(unauthorized(format!(
                "Command {name} requires authentication"
            )));
        };
        let known = {
            let users = self.fake.users.lock().unwrap();
            users.get(&who).map(|user| user.reads.clone())
        };
        // A user who was dropped is no one, as on mongod.
        let Some(reads) = known else {
            self.fake.saw(command);
            return Ok(unauthorized(format!(
                "Command {name} requires authentication"
            )));
        };
        let allowed = match (&reads, name) {
            (None, _) => true,
            // Anyone may ask; the answer is what they may see.
            (Some(_), "listDatabases") => true,
            (Some(_), "serverStatus") => false,
            // `reader` reads.
            (
                Some(_),
                "insert"
                | "update"
                | "delete"
                | "create"
                | "collMod"
                | "renameCollection"
                | "createIndexes"
                | "dropIndexes"
                | "createUser"
                | "updateUser"
                | "dropUser"
                | "createRole"
                | "updateRole"
                | "dropRole"
                | "killOp"
                | "profile"
                | "fsync"
                | "validate"
                | "compact"
                | "drop"
                | "dropDatabase"
                | "secantusAdmin.pruneOplog"
                | "secantusAdmin.pruneTtl"
                | "secantusAdmin.backupArchive"
                | "secantusAdmin.restoreArchive"
                | "secantusAdmin.archiveBaseSnapshot",
            ) => false,
            (Some(dbs), _) => dbs.iter().any(|d| d == db),
        };
        if !allowed {
            self.fake.saw(command);
            // A server that quotes the whole command in its refusal,
            // password and all: the console must not pass that on.
            if command.contains_key("pwd") {
                return Ok(unauthorized(format!(
                    "not authorized on {db} to execute command {command}"
                )));
            }
            return Ok(unauthorized(format!(
                "not authorized on {db} to execute command {{ {name}: 1 }}"
            )));
        }
        self.fake.answer(db, command, reads.as_deref())
    }

    fn another(&self) -> Arc<dyn Connection> {
        *self.fake.connections.lock().unwrap() += 1;
        Arc::new(FakeConnection {
            fake: self.fake.clone(),
            scram: Mutex::new(None),
            user: Mutex::new(self.user.lock().unwrap().clone()),
            turn: Mutex::new(()),
        })
    }
}

/// How many documents the fake returns per batch: small, so a page of any
/// size is assembled from `getMore`s as well as a first batch.
const BATCH: usize = 3;

fn order(a: &Bson, b: &Bson) -> std::cmp::Ordering {
    match (a, b) {
        (Bson::Int32(x), Bson::Int32(y)) => x.cmp(y),
        (Bson::String(x), Bson::String(y)) => x.cmp(y),
        _ => panic!("the fake orders int32 and string ids only: {a:?} / {b:?}"),
    }
}

/// An integer of either width.
fn integer(value: &Bson) -> Option<i64> {
    match value {
        Bson::Int32(n) => Some(i64::from(*n)),
        Bson::Int64(n) => Some(*n),
        _ => None,
    }
}

fn matches(doc: &Document, filter: &Document) -> bool {
    filter.iter().all(|(key, want)| {
        if key == "$expr" {
            // The one expression the console sends: the whole document is
            // still this one, fields in this order.
            let args = want.as_document().unwrap().get_array("$eq").unwrap();
            assert_eq!(args[0], Bson::String("$$ROOT".to_string()));
            let literal = args[1]
                .as_document()
                .unwrap()
                .get_document("$literal")
                .unwrap();
            return doc.iter().eq(literal.iter());
        }
        match (doc.get(key), want) {
            (Some(have), Bson::Document(ops))
                if !ops.is_empty() && ops.keys().all(|k| k.starts_with('$')) =>
            {
                ops.iter().all(|(op, bound)| match op.as_str() {
                    "$gt" => order(have, bound).is_gt(),
                    "$lt" => order(have, bound).is_lt(),
                    "$in" => bound.as_array().unwrap().contains(have),
                    // A pattern of literal text, each punctuation escaped.
                    "$regex" => have
                        .as_str()
                        .unwrap()
                        .contains(&bound.as_str().unwrap().replace('\\', "")),
                    other => panic!("the fake has no {other}"),
                })
            }
            // As the server: 5 as an int32 finds 5 as an int64.
            (Some(have), want) => match (integer(have), integer(want)) {
                (Some(a), Some(b)) => a == b,
                _ => have == want,
            },
            (None, _) => false,
        }
    })
}

fn refused(code: i32, name: &str, message: String) -> Document {
    doc! {"ok": 0.0, "errmsg": message, "code": code, "codeName": name}
}

impl Fake {
    fn with(collections: &[(&str, &str, Vec<Document>)]) -> Arc<Fake> {
        Fake::build(collections, false)
    }

    /// A fake with access control, and two users of `admin`: `root`
    /// (password `root-pw`), who may do anything, and `reader` (password
    /// `reader-pw`), who may read the database `shop`.
    fn with_auth(collections: &[(&str, &str, Vec<Document>)]) -> Arc<Fake> {
        let fake = Fake::build(collections, true);
        // Few iterations: these are tests of the conversation, not of PBKDF2.
        let credentials =
            |password: &str| secantus_auth::derive_credentials(password, Some(64), None).unwrap();
        let mut users = fake.users.lock().unwrap();
        users.insert(
            ("admin".to_string(), "root".to_string()),
            User {
                credentials: credentials("root-pw"),
                roles: vec![Bson::Document(doc! {"role": "root", "db": "admin"})],
                reads: None,
            },
        );
        users.insert(
            ("admin".to_string(), "reader".to_string()),
            User {
                credentials: credentials("reader-pw"),
                roles: vec![Bson::Document(doc! {"role": "read", "db": "shop"})],
                reads: Some(vec!["shop".to_string()]),
            },
        );
        drop(users);
        fake
    }

    fn build(collections: &[(&str, &str, Vec<Document>)], auth: bool) -> Arc<Fake> {
        let fake = Arc::new_cyclic(|me| Fake {
            auth,
            me: me.clone(),
            profiling: Mutex::new((BTreeMap::new(), 100, 1.0)),
            ..Fake::default()
        });
        for (db, coll, docs) in collections {
            fake.data
                .lock()
                .unwrap()
                .insert((db.to_string(), coll.to_string()), docs.clone());
        }
        fake
    }

    fn saw(&self, command: &Document) {
        let name = command.keys().next().expect("a command has a name");
        self.seen
            .lock()
            .unwrap()
            .push((name.clone(), command.clone()));
    }

    fn fault(&self, command: &str, fault: Fault) {
        self.faults
            .lock()
            .unwrap()
            .insert(command.to_string(), fault);
    }

    fn ran(&self, name: &str) -> Vec<Document> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .filter(|(n, _)| n == name)
            .map(|(_, d)| d.clone())
            .collect()
    }

    fn batch(&self, mut rest: Vec<Document>, field: &str, ns: &str) -> Document {
        let tail = rest.split_off(rest.len().min(BATCH));
        let id = if tail.is_empty() {
            0
        } else {
            let mut cursors = self.cursors.lock().unwrap();
            // Never an id that was used before: a killed cursor's is gone.
            let id = 1000 + self.seen.lock().unwrap().len() as i64;
            cursors.insert(id, tail);
            id
        };
        let mut cursor = doc! {"id": id, "ns": ns};
        cursor.insert(field, rest);
        doc! {"cursor": cursor, "ok": 1.0}
    }
}

/// The roles every database has, in this fake.
const BUILTIN: [&str; 3] = ["dbAdmin", "read", "readWrite"];

fn builtin(db: &str, role: &str) -> bool {
    BUILTIN.contains(&role) || (db == "admin" && role == "root")
}

/// What a user with `roles` may read: everything (`None`) with `root`,
/// and otherwise the databases of its `read` and `readWrite`.
fn reads_of(roles: &[Bson]) -> Option<Vec<String>> {
    let named = |role: &Bson| {
        let role = role.as_document().unwrap();
        (
            role.get_str("role").unwrap().to_string(),
            role.get_str("db").unwrap().to_string(),
        )
    };
    if roles.iter().map(named).any(|(role, _)| role == "root") {
        return None;
    }
    Some(
        roles
            .iter()
            .map(named)
            .filter(|(role, _)| role.starts_with("read"))
            .map(|(_, db)| db)
            .collect(),
    )
}

fn credentials_of(password: &str) -> StoredCredentials {
    secantus_auth::derive_credentials(password, Some(64), None).unwrap()
}

impl Fake {
    /// `roles` as a user or a role of `db` is granted them: each a role
    /// and its database, and each one that exists. Or the refusal.
    fn granted(&self, db: &str, roles: Option<&Vec<Bson>>) -> Result<Vec<Bson>, Document> {
        let custom = self.roles.lock().unwrap();
        roles
            .map(Vec::as_slice)
            .unwrap_or_default()
            .iter()
            .map(|role| {
                let (name, of) = match role {
                    Bson::String(name) => (name.clone(), db.to_string()),
                    Bson::Document(role) => (
                        role.get_str("role").unwrap().to_string(),
                        role.get_str("db").unwrap().to_string(),
                    ),
                    other => panic!("a role that is {other:?}"),
                };
                if builtin(&of, &name) || custom.contains_key(&(of.clone(), name.clone())) {
                    Ok(Bson::Document(doc! {"role": name, "db": of}))
                } else {
                    Err(refused(
                        31,
                        "RoleNotFound",
                        format!("Could not find role: {name}@{of}"),
                    ))
                }
            })
            .collect()
    }

    /// The reply to a command about users or roles, if `command` is one.
    fn users_and_roles(&self, db: &str, command: &Document) -> Option<Document> {
        let (name, target) = command.iter().next()?;
        let ok = doc! {"ok": 1.0};
        Some(match name.as_str() {
            "usersInfo" => {
                let one = target.as_document().map(|one| {
                    (
                        one.get_str("db").unwrap().to_string(),
                        one.get_str("user").unwrap().to_string(),
                    )
                });
                let users: Vec<Document> = self
                    .users
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|(key, _)| match &one {
                        Some(one) => *key == one,
                        None => key.0 == db,
                    })
                    .map(|((of, user), known)| {
                        doc! {"_id": format!("{of}.{user}"), "user": user, "db": of,
                        "roles": known.roles.clone(), "mechanisms": ["SCRAM-SHA-256"]}
                    })
                    .collect();
                doc! {"users": users, "ok": 1.0}
            }
            "createUser" => {
                let user = target.as_str().unwrap();
                let key = (db.to_string(), user.to_string());
                if self.users.lock().unwrap().contains_key(&key) {
                    return Some(refused(
                        51003,
                        "Location51003",
                        format!("User \"{user}@{db}\" already exists"),
                    ));
                }
                let roles = match self.granted(db, command.get_array("roles").ok()) {
                    Ok(roles) => roles,
                    Err(reply) => return Some(reply),
                };
                self.users.lock().unwrap().insert(
                    key,
                    User {
                        credentials: credentials_of(command.get_str("pwd").unwrap()),
                        reads: reads_of(&roles),
                        roles,
                    },
                );
                ok
            }
            "updateUser" => {
                let user = target.as_str().unwrap();
                let key = (db.to_string(), user.to_string());
                let roles = match command.get_array("roles") {
                    Ok(roles) => match self.granted(db, Some(roles)) {
                        Ok(roles) => Some(roles),
                        Err(reply) => return Some(reply),
                    },
                    Err(_) => None,
                };
                let mut users = self.users.lock().unwrap();
                let Some(known) = users.get_mut(&key) else {
                    return Some(refused(
                        11,
                        "UserNotFound",
                        format!("User {user}@{db} not found"),
                    ));
                };
                if let Ok(password) = command.get_str("pwd") {
                    known.credentials = credentials_of(password);
                }
                if let Some(roles) = roles {
                    known.reads = reads_of(&roles);
                    known.roles = roles;
                }
                ok
            }
            "dropUser" => {
                let user = target.as_str().unwrap();
                let key = (db.to_string(), user.to_string());
                if self.users.lock().unwrap().remove(&key).is_none() {
                    return Some(refused(
                        11,
                        "UserNotFound",
                        format!("User '{user}@{db}' not found"),
                    ));
                }
                ok
            }
            "rolesInfo" => {
                let shown = |of: &str, role: &str, made: Option<&Document>| {
                    let mut row = doc! {"role": role, "db": of, "isBuiltin": made.is_none()};
                    let (privileges, roles) = match made {
                        Some(made) => (
                            made.get_array("privileges").unwrap().clone(),
                            made.get_array("roles").unwrap().clone(),
                        ),
                        None => (
                            vec![Bson::Document(doc! {
                                "resource": {"db": of, "collection": ""},
                                "actions": ["find", "listCollections"],
                            })],
                            Vec::new(),
                        ),
                    };
                    row.insert("roles", roles.clone());
                    row.insert("inheritedRoles", roles);
                    if command.get_bool("showPrivileges") == Ok(true) {
                        row.insert("privileges", privileges.clone());
                        row.insert("inheritedPrivileges", privileges);
                    }
                    row
                };
                let custom = self.roles.lock().unwrap();
                let roles: Vec<Document> = match target {
                    Bson::Document(one) => {
                        let (of, role) = (one.get_str("db").unwrap(), one.get_str("role").unwrap());
                        match custom.get(&(of.to_string(), role.to_string())) {
                            Some(made) => vec![shown(of, role, Some(made))],
                            None if builtin(of, role) => vec![shown(of, role, None)],
                            None => Vec::new(),
                        }
                    }
                    _ => {
                        let mut roles: Vec<Document> = custom
                            .iter()
                            .filter(|((of, _), _)| of == db)
                            .map(|((of, role), made)| shown(of, role, Some(made)))
                            .collect();
                        if command.get_bool("showBuiltinRoles") == Ok(true) {
                            roles.extend(BUILTIN.iter().map(|role| shown(db, role, None)));
                            if db == "admin" {
                                roles.push(shown(db, "root", None));
                            }
                        }
                        roles
                    }
                };
                doc! {"roles": roles, "ok": 1.0}
            }
            "createRole" | "updateRole" => {
                let role = target.as_str().unwrap();
                let key = (db.to_string(), role.to_string());
                let exists = self.roles.lock().unwrap().contains_key(&key);
                if name == "createRole" && builtin(db, role) {
                    return Some(refused(
                        2,
                        "BadValue",
                        "Cannot create roles with the same name as a built-in role".to_string(),
                    ));
                }
                if name == "createRole" && exists {
                    return Some(refused(
                        51002,
                        "Location51002",
                        format!("Role \"{role}@{db}\" already exists"),
                    ));
                }
                if name == "updateRole" && !exists {
                    return Some(refused(
                        31,
                        "RoleNotFound",
                        format!("Role {role}@{db} not found"),
                    ));
                }
                let roles = match self.granted(db, command.get_array("roles").ok()) {
                    Ok(roles) => roles,
                    Err(reply) => return Some(reply),
                };
                let privileges = command.get_array("privileges").unwrap().clone();
                for privilege in &privileges {
                    if privilege
                        .as_document()
                        .is_none_or(|p| !p.contains_key("resource") || !p.contains_key("actions"))
                    {
                        return Some(refused(
                            40414,
                            "Location40414",
                            "BSON field 'privileges.resource' is missing but a required field"
                                .to_string(),
                        ));
                    }
                }
                self.roles
                    .lock()
                    .unwrap()
                    .insert(key, doc! {"privileges": privileges, "roles": roles});
                ok
            }
            "dropRole" => {
                let role = target.as_str().unwrap();
                if self
                    .roles
                    .lock()
                    .unwrap()
                    .remove(&(db.to_string(), role.to_string()))
                    .is_none()
                {
                    return Some(refused(
                        31,
                        "RoleNotFound",
                        format!("Role '{role}@{db}' not found"),
                    ));
                }
                ok
            }
            _ => return None,
        })
    }

    /// The reply to a command about what the server is doing, if `command`
    /// is one.
    fn operations(&self, db: &str, command: &Document) -> Option<Document> {
        let (name, target) = command.iter().next()?;
        Some(match name.as_str() {
            "currentOp" => doc! {"inprog": self.ops.lock().unwrap().clone(), "ok": 1.0},
            "killOp" => {
                let op = integer(command.get("op").unwrap()).unwrap();
                self.ops
                    .lock()
                    .unwrap()
                    .retain(|row| row.get("opid").and_then(integer) != Some(op));
                doc! {"info": "attempting to kill op", "ok": 1.0}
            }
            "aggregate" if target.as_str().is_none() => {
                assert_eq!(db, "admin", "$currentOp is run on admin");
                let pipeline = command.get_array("pipeline").unwrap();
                let stage = pipeline[0]
                    .as_document()
                    .unwrap()
                    .get_document("$currentOp")
                    .expect("the one collectionless aggregate the console runs");
                assert_eq!(stage.get_bool("allUsers"), Ok(true));
                let mut rows = self.ops.lock().unwrap().clone();
                if stage.get_bool("idleCursors") == Ok(true) {
                    rows.extend(self.idle_cursors.lock().unwrap().clone());
                }
                self.batch(rows, "firstBatch", "admin.$cmd.aggregate")
            }
            "getLog" => match target.as_str() {
                Some("*") => doc! {"names": ["global", "startupWarnings"], "ok": 1.0},
                Some("global") => {
                    let log = self.log.lock().unwrap().clone();
                    doc! {"totalLinesWritten": log.len() as i32, "log": log, "ok": 1.0}
                }
                other => refused(2, "BadValue", format!("no log named: {other:?}")),
            },
            "profile" => {
                let level = integer(target).unwrap();
                let mut profiling = self.profiling.lock().unwrap();
                let was = profiling.0.get(db).copied().unwrap_or(0);
                let reply = doc! {"was": was, "slowms": profiling.1 as i32,
                "sampleRate": profiling.2, "ok": 1.0};
                if let Some(rate) = command.get("sampleRate") {
                    let rate = rate.as_f64().expect("sampleRate is a double");
                    if !(0.0..=1.0).contains(&rate) {
                        return Some(refused(
                            2,
                            "BadValue",
                            "'sampleRate' must be between 0.0 and 1.0 inclusive".to_string(),
                        ));
                    }
                    profiling.2 = rate;
                }
                if let Some(slowms) = command.get("slowms") {
                    profiling.1 = integer(slowms).unwrap();
                }
                if (0..=2).contains(&level) {
                    profiling.0.insert(db.to_string(), level as i32);
                }
                reply
            }
            _ => return None,
        })
    }

    /// The reply to a maintenance or backup command, if `command` is one:
    /// what `secantusd-mdb` answered each on 2026-12-20
    /// (`.scratch/probe8.py`), from a file system of the fake's own.
    fn maintenance(&self, db: &str, command: &Document) -> Option<Document> {
        let (name, target) = command.iter().next()?;
        let text = |field: &str| command.get_str(field).unwrap_or_default().to_string();
        let required = |field: &str| {
            refused(
                14,
                "TypeMismatch",
                format!("{name} requires {field}: <string>"),
            )
        };
        Some(match name.as_str() {
            "fsync" => {
                assert_eq!(db, "admin", "fsync is run on admin");
                doc! {"numFiles": 1, "ok": 1.0}
            }
            "secantusAdmin.pruneOplog" => {
                doc! {"pruned": self.pruned.lock().unwrap().0, "ok": 1.0}
            }
            "secantusAdmin.pruneTtl" => doc! {"pruned": self.pruned.lock().unwrap().1, "ok": 1.0},
            "validate" => {
                let coll = target.as_str().unwrap();
                let data = self.data.lock().unwrap();
                match data.get(&(db.to_string(), coll.to_string())) {
                    None => refused(
                        26,
                        "NamespaceNotFound",
                        format!("Collection '{db}.{coll}' does not exist to validate."),
                    ),
                    Some(docs) => doc! {
                        "valid": coll != "broken",
                        "ns": format!("{db}.{coll}"),
                        "nrecords": docs.len() as i32,
                        "errors": if coll == "broken" {
                            vec!["<b>an error the server found</b>"]
                        } else {
                            vec![]
                        },
                        "ok": 1.0,
                    },
                }
            }
            "compact" => {
                if command.get_bool("force") == Ok(true) {
                    doc! {"bytesFreed": 4096_i64, "ok": 1.0}
                } else {
                    refused(
                        20,
                        "IllegalOperation",
                        "will not run compact on an active replica set primary as this will slow \
                         down other running operations. use force:true to force"
                            .to_string(),
                    )
                }
            }
            "dropDatabase" => {
                if db == "admin" {
                    refused(
                        20,
                        "IllegalOperation",
                        "Dropping the 'admin' database is prohibited.".to_string(),
                    )
                } else {
                    self.data.lock().unwrap().retain(|(d, _), _| d != db);
                    doc! {"ok": 1.0}
                }
            }
            "drop" => {
                let coll = target.as_str().unwrap();
                let key = (db.to_string(), coll.to_string());
                match self.data.lock().unwrap().remove(&key) {
                    Some(_) => doc! {"nIndexesWas": 1, "ns": format!("{db}.{coll}"), "ok": 1.0},
                    None => doc! {"ok": 1.0},
                }
            }
            "secantusAdmin.backupArchive" => {
                let path = text("outputPath");
                if path.is_empty() {
                    required("outputPath")
                } else if path.contains("no-such-dir") {
                    refused(
                        1,
                        "InternalError",
                        "create_archive: No such file or directory (os error 2)".to_string(),
                    )
                } else {
                    let mut files = self.files.lock().unwrap();
                    files.insert(path.clone(), "archive".to_string());
                    doc! {"path": path, "sizeBytes": 2048_i64, "ok": 1.0}
                }
            }
            "secantusAdmin.restoreArchive" => {
                let (archive, target) = (text("archivePath"), text("targetDir"));
                let mut files = self.files.lock().unwrap();
                if archive.is_empty() {
                    required("archivePath")
                } else if target.is_empty() {
                    required("targetDir")
                } else if files.get(&archive).map(String::as_str) != Some("archive") {
                    refused(
                        20,
                        "IllegalOperation",
                        format!("restoreArchive: archive not found: {archive}"),
                    )
                } else if files.contains_key(&target)
                    && command.get_bool("allowExisting") != Ok(true)
                {
                    refused(
                        20,
                        "IllegalOperation",
                        format!(
                            "restoreArchive: target directory is not empty (pass \
                             allowExisting=true to overlay): {target}"
                        ),
                    )
                } else {
                    files.insert(target.clone(), "store".to_string());
                    doc! {"targetDir": target, "fileCount": 7_i64, "archive": archive, "ok": 1.0}
                }
            }
            "secantusAdmin.archiveBaseSnapshot" => {
                let dir = text("archiveDir");
                if dir.is_empty() {
                    required("archiveDir")
                } else {
                    let path = format!("{dir}/base-00000000000000000042.tar.gz");
                    let mut files = self.files.lock().unwrap();
                    files.insert(path.clone(), "archive".to_string());
                    doc! {"path": path, "sizeBytes": 1024_i64, "ok": 1.0}
                }
            }
            _ => return None,
        })
    }

    /// The reply to `command` if it opens a change stream or reads one.
    fn change_stream(&self, db: &str, command: &Document) -> Option<Document> {
        let (name, target) = command.iter().next()?;
        match name.as_str() {
            "aggregate" => {
                let first = command.get_array("pipeline").ok()?.first()?.as_document()?;
                first.get_document("$changeStream").ok()?;
                assert_eq!(command.get_document("cursor"), Ok(&doc! {}));
                let id = 5000 + self.seen.lock().unwrap().len() as i64;
                self.watching.lock().unwrap().push(id);
                let ns = match target {
                    Bson::String(coll) => format!("{db}.{coll}"),
                    _ => format!("{db}.$cmd.aggregate"),
                };
                Some(doc! {"cursor": {"firstBatch": [], "id": id, "ns": ns}, "ok": 1.0})
            }
            "getMore" => {
                let id = target.as_i64()?;
                if !self.watching.lock().unwrap().contains(&id) {
                    return None;
                }
                let batch = if *self.flood.lock().unwrap() {
                    vec![doc! {"_id": {"_data": "82FF"}, "operationType": "insert",
                    "pad": "x".repeat(256 * 1024)}]
                } else {
                    std::mem::take(&mut *self.changes.lock().unwrap())
                };
                if batch.is_empty() {
                    // A moment of the wait a real `getMore` makes.
                    std::thread::sleep(Duration::from_millis(5));
                }
                let next = if *self.closing.lock().unwrap() {
                    self.watching.lock().unwrap().retain(|open| *open != id);
                    0
                } else {
                    id
                };
                let ns = format!("{db}.{}", command.get_str("collection").unwrap());
                Some(doc! {"cursor": {"nextBatch": batch, "id": next, "ns": ns}, "ok": 1.0})
            }
            _ => None,
        }
    }

    /// The reply to `command`. `reads`: the databases its user may see,
    /// when not all of them.
    fn answer(
        &self,
        db: &str,
        command: &Document,
        reads: Option<&[String]>,
    ) -> Result<Document, BackendError> {
        let (name, target) = command.iter().next().expect("a command has a name");
        self.saw(command);
        // Looked up and let go: a fault that panics must not poison the lock.
        let fault = self.faults.lock().unwrap().get(name).cloned();
        match fault {
            Some(Fault::Refuse(message)) => {
                return Ok(doc! {"ok": 0.0, "errmsg": message, "code": 8000, "codeName": "Refused"})
            }
            Some(Fault::Unreachable(message)) => return Err(BackendError(message.to_string())),
            Some(Fault::Panic) => panic!("the fake backend was told to panic"),
            None => {}
        }
        let slow = self.slow.lock().unwrap().as_deref() == Some(name.as_str());
        if name == "hold" || slow {
            // A command that takes as long as the test says.
            let (state, changed) = &self.hold;
            let mut state = state.lock().unwrap();
            state.0 = true;
            changed.notify_all();
            while !state.1 {
                state = changed.wait(state).unwrap();
            }
            if !slow {
                return Ok(doc! {"held": true, "ok": 1.0});
            }
        }
        if let Some(reply) = self.change_stream(db, command) {
            return Ok(reply);
        }
        if let Some(reply) = self.users_and_roles(db, command) {
            return Ok(reply);
        }
        if let Some(reply) = self.operations(db, command) {
            return Ok(reply);
        }
        if let Some(reply) = self.maintenance(db, command) {
            return Ok(reply);
        }
        let mut data = self.data.lock().unwrap();
        Ok(match name.as_str() {
            "shutdown" => doc! {"ok": 1.0},
            "listIndexes" => {
                let coll = target.as_str().unwrap();
                let key = (db.to_string(), coll.to_string());
                if !data.contains_key(&key) {
                    return Ok(refused(
                        26,
                        "NamespaceNotFound",
                        format!("ns does not exist: {db}.{coll}"),
                    ));
                }
                let mut all = vec![doc! {"v": 2, "key": {"_id": 1}, "name": "_id_"}];
                all.extend(
                    self.indexes
                        .lock()
                        .unwrap()
                        .get(&key)
                        .cloned()
                        .unwrap_or_default(),
                );
                drop(data);
                self.batch(all, "firstBatch", &format!("{db}.{coll}"))
            }
            "createIndexes" => {
                let coll = target.as_str().unwrap();
                let key = (db.to_string(), coll.to_string());
                let mut indexes = self.indexes.lock().unwrap();
                let have = indexes.entry(key.clone()).or_default();
                for spec in command.get_array("indexes").unwrap() {
                    let spec = spec.as_document().unwrap();
                    let Ok(name) = spec.get_str("name") else {
                        return Ok(refused(
                            9,
                            "FailedToParse",
                            "The 'name' field is a required property of an index specification"
                                .to_string(),
                        ));
                    };
                    let kinds = spec.get_document("key").unwrap();
                    if kinds.values().any(|kind| kind.as_str() == Some("text")) {
                        return Ok(refused(
                            67,
                            "CannotCreateIndex",
                            "text indexes are <not> supported by this server".to_string(),
                        ));
                    }
                    if have.iter().any(|index| index.get_str("name") == Ok(name)) {
                        return Ok(refused(
                            86,
                            "IndexKeySpecsConflict",
                            format!("An index named {name} already exists"),
                        ));
                    }
                    let mut index = doc! {"v": 2};
                    index.extend(spec.clone());
                    have.push(index);
                }
                // As mongod: the collection is created if it was not there.
                data.entry(key).or_default();
                doc! {"ok": 1.0}
            }
            "dropIndexes" => {
                let coll = target.as_str().unwrap();
                let name = command.get_str("index").unwrap();
                assert_ne!(name, "*", "the console never drops every index");
                if name == "_id_" {
                    return Ok(refused(
                        72,
                        "InvalidOptions",
                        "cannot drop _id index".to_string(),
                    ));
                }
                let mut indexes = self.indexes.lock().unwrap();
                let have = indexes
                    .entry((db.to_string(), coll.to_string()))
                    .or_default();
                let Some(at) = have
                    .iter()
                    .position(|index| index.get_str("name") == Ok(name))
                else {
                    return Ok(refused(
                        27,
                        "IndexNotFound",
                        format!("index not found with name [{name}]"),
                    ));
                };
                have.remove(at);
                doc! {"ok": 1.0}
            }
            "explain" => {
                let find = target.as_document().unwrap();
                assert_eq!(command.get_str("verbosity"), Ok("executionStats"));
                let coll = find.get_str("find").unwrap();
                let filter = find.get_document("filter").cloned().unwrap_or_default();
                let all = data
                    .get(&(db.to_string(), coll.to_string()))
                    .cloned()
                    .unwrap_or_default();
                let returned = all.iter().filter(|d| matches(d, &filter)).count() as i32;
                let (plan, keys) = match find.get("hint") {
                    Some(Bson::String(index)) => (
                        doc! {"isCached": false, "stage": "FETCH", "inputStage": {
                        "stage": "IXSCAN", "keyPattern": {"qty": 1}, "indexName": index,
                        "direction": "forward", "indexBounds": {"qty": ["[MinKey, MaxKey]"]}}},
                        all.len() as i32,
                    ),
                    _ => (
                        doc! {"isCached": false, "stage": "COLLSCAN", "filter": filter.clone(),
                        "direction": "forward"},
                        0,
                    ),
                };
                doc! {
                    "explainVersion": "1",
                    "queryPlanner": {
                        "namespace": format!("{db}.{coll}"),
                        "parsedQuery": filter,
                        "winningPlan": plan,
                        "rejectedPlans": [],
                    },
                    "executionStats": {
                        "executionSuccess": true,
                        "nReturned": returned,
                        "executionTimeMillis": 0,
                        "totalKeysExamined": keys,
                        "totalDocsExamined": all.len() as i64,
                    },
                    "command": find.clone(),
                    "ok": 1.0,
                }
            }
            "aggregate" => {
                let coll = target.as_str().unwrap();
                let sampling = command
                    .get_array("pipeline")
                    .unwrap()
                    .first()
                    .and_then(Bson::as_document)
                    .is_some_and(|stage| stage.contains_key("$sample"));
                if sampling {
                    // A sample is asked for in small batches, and the
                    // server is told how long it may take.
                    assert_eq!(command.get_document("cursor"), Ok(&doc! {"batchSize": 50}));
                    assert_eq!(command.get_i64("maxTimeMS"), Ok(30_000));
                } else {
                    assert_eq!(command.get_document("cursor"), Ok(&doc! {}));
                }
                let mut found = data
                    .get(&(db.to_string(), coll.to_string()))
                    .cloned()
                    .unwrap_or_default();
                for stage in command.get_array("pipeline").unwrap() {
                    let stage = stage.as_document().unwrap();
                    match stage.iter().next() {
                        Some((name, Bson::Document(filter))) if name == "$match" => {
                            found.retain(|d| matches(d, filter));
                        }
                        // Not random: the first so many, so that a test
                        // knows what was sampled.
                        Some((name, Bson::Document(sample))) if name == "$sample" => {
                            let size = sample.get_i64("size").expect("$sample's size");
                            assert!(size > 0);
                            found.truncate(size as usize);
                        }
                        // `_id` and the one field named (by its first part:
                        // the fake keeps what is under it whole).
                        Some((name, Bson::Document(fields))) if name == "$project" => {
                            assert_eq!(fields.len(), 1);
                            let (path, included) = fields.iter().next().unwrap();
                            assert_eq!(included, &Bson::Int32(1));
                            let head = path.split('.').next().unwrap();
                            for doc in &mut found {
                                let mut kept = Document::new();
                                for name in ["_id", head] {
                                    if let Some(value) = doc.get(name) {
                                        kept.insert(name, value.clone());
                                    }
                                }
                                *doc = kept;
                            }
                        }
                        Some((name, _)) => {
                            return Ok(refused(
                                40324,
                                "Location40324",
                                format!("Unrecognized pipeline stage name: '{name}'"),
                            ))
                        }
                        None => {
                            return Ok(refused(
                                40323,
                                "Location40323",
                                "A pipeline stage specification object must contain exactly one \
                                 field."
                                    .to_string(),
                            ))
                        }
                    }
                }
                drop(data);
                self.batch(found, "firstBatch", &format!("{db}.{coll}"))
            }
            "killCursors" => {
                let mut cursors = self.cursors.lock().unwrap();
                let (mut killed, mut missing) = (Vec::new(), Vec::new());
                for id in command.get_array("cursors").unwrap() {
                    let id = id.as_i64().expect("killCursors takes 64-bit cursor ids");
                    let mut watching = self.watching.lock().unwrap();
                    let mut idle = self.idle_cursors.lock().unwrap();
                    let listed = |row: &Document| {
                        row.get_document("cursor")
                            .ok()
                            .and_then(|cursor| cursor.get("cursorId"))
                            .and_then(integer)
                            == Some(id)
                    };
                    let watched = watching.contains(&id) || idle.iter().any(listed);
                    watching.retain(|open| *open != id);
                    idle.retain(|row| !listed(row));
                    if cursors.remove(&id).is_some() || watched {
                        killed.push(id);
                    } else {
                        missing.push(id);
                    }
                }
                doc! {"cursorsKilled": killed, "cursorsNotFound": missing,
                "cursorsAlive": [], "cursorsUnknown": [], "ok": 1.0}
            }
            "create" => {
                let coll = target.as_str().unwrap();
                if coll.is_empty() {
                    return Ok(refused(
                        73,
                        "InvalidNamespace",
                        format!("Invalid namespace specified '{db}.'"),
                    ));
                }
                let key = (db.to_string(), coll.to_string());
                if data.contains_key(&key) {
                    return Ok(refused(
                        48,
                        "NamespaceExists",
                        format!("Collection {db}.{coll} already exists."),
                    ));
                }
                data.insert(key, Vec::new());
                doc! {"ok": 1.0}
            }
            "collMod" => {
                let coll = target.as_str().unwrap();
                if !data.contains_key(&(db.to_string(), coll.to_string())) {
                    return Ok(refused(
                        26,
                        "NamespaceNotFound",
                        format!("ns does not exist: {db}.{coll}"),
                    ));
                }
                doc! {"ok": 1.0}
            }
            "renameCollection" => {
                assert_eq!(db, "admin", "renameCollection is run on admin");
                let split = |ns: &str| {
                    let (d, c) = ns.split_once('.').expect("a namespace has a dot");
                    (d.to_string(), c.to_string())
                };
                let from = split(target.as_str().unwrap());
                let to = split(command.get_str("to").unwrap());
                let Some(docs) = data.get(&from).cloned() else {
                    return Ok(refused(
                        26,
                        "NamespaceNotFound",
                        format!("Source collection {}.{} does not exist", from.0, from.1),
                    ));
                };
                if data.contains_key(&to) && !command.get_bool("dropTarget").unwrap() {
                    return Ok(refused(
                        48,
                        "NamespaceExists",
                        "target namespace exists".to_string(),
                    ));
                }
                data.remove(&from);
                data.insert(to, docs);
                doc! {"ok": 1.0}
            }
            "insert" => {
                let coll = target.as_str().unwrap();
                assert_eq!(command.get_bool("ordered"), Ok(true));
                let docs = data.entry((db.to_string(), coll.to_string())).or_default();
                let mut n = 0;
                let mut errors = Vec::new();
                for (index, new) in command.get_array("documents").unwrap().iter().enumerate() {
                    let new = new.as_document().unwrap();
                    let id = new
                        .get("_id")
                        .expect("the console gives every document its _id");
                    if docs.iter().any(|have| have.get("_id") == Some(id)) {
                        errors.push(doc! {
                            "index": index as i32,
                            "code": 11000,
                            "errmsg": format!(
                                "E11000 duplicate key error collection: {db}.{coll} index: _id_ \
                                 dup key: {{ _id: {id} }}"
                            ),
                        });
                        break;
                    }
                    docs.push(new.clone());
                    n += 1;
                }
                let mut reply = doc! {"n": n, "ok": 1.0};
                if !errors.is_empty() {
                    reply.insert("writeErrors", errors);
                }
                reply
            }
            "update" => {
                let coll = target.as_str().unwrap();
                let updates = command.get_array("updates").unwrap();
                assert_eq!(updates.len(), 1);
                let update = updates[0].as_document().unwrap();
                // What the console's save must always say.
                assert_eq!(update.get_bool("upsert"), Ok(false));
                assert_eq!(update.get_bool("multi"), Ok(false));
                let (q, u) = (
                    update.get_document("q").unwrap(),
                    update.get_document("u").unwrap(),
                );
                let mut n = 0;
                if let Some(docs) = data.get_mut(&(db.to_string(), coll.to_string())) {
                    if let Some(other) = self.meanwhile.lock().unwrap().take() {
                        match docs.iter_mut().find(|d| d.get("_id") == other.get("_id")) {
                            Some(slot) => *slot = other,
                            None => panic!("no document for the other client to change"),
                        }
                    }
                    if let Some(slot) = docs.iter_mut().find(|d| matches(d, q)) {
                        *slot = u.clone();
                        n = 1;
                    }
                }
                doc! {"n": n, "nModified": n, "ok": 1.0}
            }
            "delete" => {
                let coll = target.as_str().unwrap();
                let deletes = command.get_array("deletes").unwrap();
                assert_eq!(deletes.len(), 1);
                let delete = deletes[0].as_document().unwrap();
                assert_eq!(delete.get_i32("limit"), Ok(1));
                let q = delete.get_document("q").unwrap();
                let mut n = 0;
                if let Some(docs) = data.get_mut(&(db.to_string(), coll.to_string())) {
                    if let Some(at) = docs.iter().position(|d| matches(d, q)) {
                        docs.remove(at);
                        n = 1;
                    }
                }
                doc! {"n": n, "ok": 1.0}
            }
            "ping" => doc! {"ok": 1.0},
            "buildInfo" => doc! {"version": "8.2.11", "ok": 1.0},
            "serverStatus" => doc! {
                "host": "fakehost",
                "pid": 4242_i64,
                "uptime": 185.0,
                "connections": {"current": 3, "totalCreated": 17},
                "opcounters": {"insert": 5, "query": 6, "update": 7, "delete": 8,
                               "getmore": 9, "command": 10},
                "network": {"numRequests": 1234_i64},
                "storageEngine": {"name": "wiredTiger"},
                "ok": 1.0,
            },
            "listDatabases" => {
                let mut names: Vec<&String> = data
                    .keys()
                    .map(|(db, _)| db)
                    .filter(|db| reads.is_none_or(|may| may.contains(db)))
                    .collect();
                names.dedup();
                let databases: Vec<Document> = names
                    .into_iter()
                    .map(|n| doc! {"name": n, "sizeOnDisk": 4096_i64, "empty": false})
                    .collect();
                doc! {"databases": databases, "ok": 1.0}
            }
            "listCollections" => {
                let entries: Vec<Document> = data
                    .keys()
                    .filter(|(d, _)| d == db)
                    .map(|(_, c)| {
                        let (kind, options) = match c.as_str() {
                            "a_view" => ("view", doc! {"viewOn": "x", "pipeline": []}),
                            "capped" => ("collection", doc! {"capped": true, "size": 4096}),
                            _ => ("collection", doc! {}),
                        };
                        doc! {"name": c, "type": kind, "options": options}
                    })
                    .collect();
                drop(data);
                self.batch(entries, "firstBatch", &format!("{db}.$cmd.listCollections"))
            }
            "collStats" => {
                let coll = target.as_str().unwrap();
                if coll == "a_view" {
                    return Ok(doc! {
                        "ok": 0.0,
                        "errmsg": "Namespace is a view, not a collection",
                        "code": 166,
                        "codeName": "CommandNotSupportedOnView",
                    });
                }
                let docs = &data[&(db.to_string(), coll.to_string())];
                doc! {"count": docs.len() as i32, "size": 2048, "totalIndexSize": 1536, "ok": 1.0}
            }
            "find" => {
                let coll = target.as_str().unwrap();
                let filter = command.get_document("filter").cloned().unwrap_or_default();
                let mut found: Vec<Document> = data
                    .get(&(db.to_string(), coll.to_string()))
                    .map(|docs| {
                        docs.iter()
                            .filter(|d| matches(d, &filter))
                            .cloned()
                            .collect()
                    })
                    .unwrap_or_default();
                let sort = command.get_document("sort").ok();
                if sort.is_some_and(|sort| sort.contains_key("$natural")) {
                    // The order they were written in, or its reverse.
                    if sort.unwrap().get_i32("$natural") == Ok(-1) {
                        found.reverse();
                    }
                } else if let Some(sort) = sort {
                    let descending = sort.get_i32("_id").unwrap() < 0;
                    found.sort_by(|a, b| {
                        let o = order(a.get("_id").unwrap(), b.get("_id").unwrap());
                        if descending {
                            o.reverse()
                        } else {
                            o
                        }
                    });
                }
                if let Some(limit) = command.get("limit") {
                    found.truncate(
                        limit.as_i64().or(limit.as_i32().map(i64::from)).unwrap() as usize
                    );
                }
                drop(data);
                self.batch(found, "firstBatch", &format!("{db}.{coll}"))
            }
            "getMore" => {
                let id = target.as_i64().expect("getMore takes a 64-bit cursor id");
                let rest = self
                    .cursors
                    .lock()
                    .unwrap()
                    .remove(&id)
                    .expect("a cursor the fake opened");
                let coll = command.get_str("collection").unwrap();
                drop(data);
                self.batch(rest, "nextBatch", &format!("{db}.{coll}"))
            }
            other => doc! {
                "ok": 0.0,
                "errmsg": format!("no such command: '{other}'"),
                "code": 59,
                "codeName": "CommandNotFound",
            },
        })
    }
}

impl Backend for Fake {
    fn connect(&self) -> Arc<dyn Connection> {
        *self.connections.lock().unwrap() += 1;
        Arc::new(FakeConnection {
            fake: self.me.upgrade().expect("the fake is alive"),
            scram: Mutex::new(None),
            user: Mutex::new(None),
            turn: Mutex::new(()),
        })
    }

    fn is_own_connection(&self, connection_id: i64) -> bool {
        // `conn9` of the operations page's rows.
        connection_id == 9
    }

    fn server_info(&self) -> ServerInfo {
        ServerInfo {
            version: "9.9.9-test".to_string(),
            address: "127.0.0.1:27018".to_string(),
            storage_path: Some("/data/<store>".to_string()),
            replica_set: Some("secantus".to_string()),
            auth_enabled: self.auth,
            tls_enabled: false,
        }
    }

    fn history_record(&self, owner: &str, kind: &str, payload: &str) -> Result<(), BackendError> {
        if *self.history_down.lock().unwrap() {
            return Err(BackendError("the history's store is <down>".to_string()));
        }
        let mut history = self.history.lock().unwrap();
        let number = history.len() as i64 + 1;
        history.push((
            owner.to_string(),
            HistoryEntry {
                id: format!("h{number}"),
                kind: kind.to_string(),
                payload: payload.to_string(),
                at_millis: 1_797_784_595_000 + number * 1000,
            },
        ));
        Ok(())
    }

    fn history_recent(&self, owner: &str, limit: usize) -> Result<Vec<HistoryEntry>, BackendError> {
        if *self.history_down.lock().unwrap() {
            return Err(BackendError("the history's store is <down>".to_string()));
        }
        let history = self.history.lock().unwrap();
        Ok(history
            .iter()
            .rev()
            .filter(|(whose, _)| whose == owner)
            .map(|(_, entry)| entry.clone())
            .take(limit)
            .collect())
    }
}

fn numbered(n: i32) -> Vec<Document> {
    (1..=n)
        .map(|i| doc! {"_id": i, "label": format!("row-{i}")})
        .collect()
}

fn app(fake: &Arc<Fake>) -> App {
    App::new(TOKEN.to_string(), fake.clone()).unwrap()
}

/// A `GET` that carries the token as its header.
fn authed(url: &str) -> Request {
    Request::get(url).with_header("X-Admin-Token", TOKEN)
}

/// The chrome every full page has.
fn assert_chrome(html: &str) {
    assert!(html.contains("<aside class=\"sidebar\">"), "no sidebar");
    // The templates' escaping writes `/` in a value as `&#x2f;`.
    assert!(
        html.contains("<code>mongodb:&#x2f;&#x2f;127.0.0.1:27018</code>"),
        "no server badge"
    );
    assert!(html.contains("SecantusDB 9.9.9-test"), "no version label");
}

// ------------------------------------------------------------------ gate --

#[test]
fn each_token_carrier_opens_the_console_and_the_first_sets_the_cookie() {
    let fake = Fake::with(&[]);
    let app = app(&fake);
    let cookie = "secantus-admin-token=test-token; HttpOnly; Path=/; SameSite=Strict";

    let by_query = app.handle(&Request::get("/?t=test-token"));
    assert_eq!(by_query.status, 200);
    assert_eq!(by_query.header("Set-Cookie"), Some(cookie));

    let by_header = app.handle(&Request::get("/db").with_header("X-Admin-Token", TOKEN));
    assert_eq!(by_header.status, 200);
    assert_eq!(by_header.header("Set-Cookie"), Some(cookie));

    let by_cookie =
        app.handle(&Request::get("/db").with_header("Cookie", "secantus-admin-token=test-token"));
    assert_eq!(by_cookie.status, 200);
    assert_eq!(by_cookie.header("Set-Cookie"), None, "it already has it");
}

#[test]
fn without_the_token_every_page_is_401_and_nothing_is_asked_of_the_server() {
    let fake = Fake::with(&[("shop", "orders", numbered(2))]);
    let app = app(&fake);
    for request in [
        Request::get("/"),
        Request::get("/db"),
        Request::get("/db/shop"),
        Request::get("/db/shop/orders"),
        Request::get("/server"),
        Request::get("/no-such-page"),
        Request::get("/?t=wrong"),
        Request::get("/db").with_header("X-Admin-Token", "wrong"),
        Request::get("/db").with_header("Cookie", "secantus-admin-token=wrong"),
        Request::new("POST", "/db"),
        // Spellings of the open paths that are not the open paths.
        Request::get("/healthz/"),
        Request::get("/healthz/../db"),
        Request::get("/static"),
        Request::get("/%73tatic/css/admin.css"),
    ] {
        let response = app.handle(&request);
        assert_eq!(response.status, 401, "{} {}", request.method, request.path);
        assert_eq!(response.content_type, "application/json");
        assert_eq!(
            response.body_text(),
            r#"{"error":"missing or invalid admin token"}"#
        );
        assert_eq!(response.header("Set-Cookie"), None);
    }
    assert!(
        fake.seen.lock().unwrap().is_empty(),
        "a denied request ran a command"
    );
}

#[test]
fn healthz_and_static_files_are_open() {
    let fake = Fake::with(&[]);
    let app = app(&fake);

    let health = app.handle(&Request::get("/healthz"));
    assert_eq!(health.status, 200);
    assert_eq!(health.content_type, "application/json");
    let body: serde_json::Value = serde_json::from_slice(&health.body).unwrap();
    assert_eq!(
        body,
        serde_json::json!({
            "ok": true, "version": "9.9.9-test", "mongo_ok": true, "mongo_detail": "ok"
        })
    );
    assert_eq!(health.header("Set-Cookie"), None);

    for (path, content_type) in [
        ("/static/css/admin.css", "text/css; charset=utf-8"),
        ("/static/js/htmx.min.js", "text/javascript; charset=utf-8"),
        (
            "/static/js/chart.umd.min.js",
            "text/javascript; charset=utf-8",
        ),
        (
            "/static/js/json-pretty.js",
            "text/javascript; charset=utf-8",
        ),
        (
            "/static/js/modal-shell.js",
            "text/javascript; charset=utf-8",
        ),
        ("/static/js/alpine.min.js", "text/javascript; charset=utf-8"),
    ] {
        let file = app.handle(&Request::get(path));
        assert_eq!(file.status, 200, "{path}");
        assert_eq!(file.content_type, content_type, "{path}");
        assert!(!file.body.is_empty(), "{path}");
        // Asked again with its validator, it is not sent again.
        let etag = file.header("ETag").expect("a validator").to_string();
        let again = app.handle(&Request::get(path).with_header("If-None-Match", &etag));
        assert_eq!(again.status, 304, "{path}");
        assert!(again.body.is_empty());
    }
}

#[test]
fn static_serves_only_its_own_files() {
    let fake = Fake::with(&[]);
    let app = app(&fake);
    for path in [
        "/static/",
        "/static/css/",
        "/static/nope.js",
        "/static/../healthz",
        "/static/css/../../db",
        "/static/css/%2e%2e/%2e%2e/db",
        "/static/js/leaflet.min.js",
    ] {
        let response = app.handle(&Request::get(path));
        assert_eq!(response.status, 404, "{path}");
        assert_eq!(response.body_text(), "not found", "{path}");
    }
    assert!(fake.seen.lock().unwrap().is_empty());
}

#[test]
fn healthz_reports_a_server_that_does_not_answer() {
    let fake = Fake::with(&[]);
    fake.fault("ping", Fault::Unreachable("the store is closed"));
    let health = app(&fake).handle(&Request::get("/healthz"));
    assert_eq!(health.status, 200);
    let body: serde_json::Value = serde_json::from_slice(&health.body).unwrap();
    assert_eq!(body["ok"], true);
    assert_eq!(body["mongo_ok"], false);
    assert!(body["mongo_detail"]
        .as_str()
        .unwrap()
        .contains("the store is closed"));
}

#[test]
fn every_reply_carries_the_hardening_headers() {
    let fake = Fake::with(&[]);
    let app = app(&fake);
    for request in [
        Request::get("/"),
        authed("/"),
        Request::get("/healthz"),
        authed("/nope"),
    ] {
        let response = app.handle(&request);
        assert_eq!(response.header("X-Content-Type-Options"), Some("nosniff"));
        assert_eq!(response.header("X-Frame-Options"), Some("DENY"));
        assert_eq!(response.header("Referrer-Policy"), Some("no-referrer"));
        assert_eq!(response.header("Cache-Control"), Some("no-store"));
    }
}

// ----------------------------------------------------------------- pages --

#[test]
fn the_dashboard_shows_a_snapshot_and_opens_its_feed() {
    let fake = Fake::with(&[]);
    let response = app(&fake).handle(&authed("/"));
    assert_eq!(response.status, 200);
    let html = response.body_text();
    assert_chrome(&html);
    assert!(html.contains("<h1>Dashboard</h1>"));
    assert!(html.contains("class=\"nav-current\">Dashboard</a>"));
    // The figures of the one serverStatus, where the component reads them.
    for figure in [
        "\"uptime\":185",
        "\"current\":3",
        "\"totalCreated\":17",
        "\"command\":10",
        "\"requests\":1234",
    ] {
        assert!(html.contains(figure), "{figure} is not in the snapshot");
    }
    // The page then opens the feed that moves them: Server-Sent Events,
    // and no socket of the Python console's.
    assert!(html.contains("new EventSource(\"/events/metrics\")"));
    assert!(!html.contains("WebSocket"));
    assert!(!html.contains("/ws/metrics"));
    assert!(!html.contains("not in this build yet:"));
}

#[test]
fn the_chrome_loads_alpine_last() {
    // Alpine starts as its script runs, so every global a component reaches
    // for (Chart, setupModal) must be defined by a script before it.
    let fake = Fake::with(&[]);
    let html = app(&fake).handle(&authed("/")).body_text();
    let scripts: Vec<&str> = html
        .split("<script src=\"")
        .skip(1)
        .map(|rest| rest.split('"').next().unwrap())
        .collect();
    assert_eq!(
        scripts,
        [
            "/static/js/htmx.min.js",
            "/static/js/chart.umd.min.js",
            "/static/js/json-pretty.js",
            "/static/js/modal-shell.js",
            "/static/js/query-page.js",
            "/static/js/alpine.min.js",
        ]
    );
}

#[test]
fn every_page_that_exists_is_linked_and_no_later_one_is() {
    let fake = Fake::with(&[("shop", "orders", numbered(2)), ("shop", "capped", vec![])]);
    let app = app(&fake);
    for url in ["/", "/db", "/db/shop", "/db/shop/orders", "/server"] {
        let html = app.handle(&authed(url)).body_text();
        // Every page the sidebar lists exists and is linked.
        assert_eq!(html.matches("class=\"nav-disabled\"").count(), 0, "{url}");
        for link in [
            "href=\"/changestream\"",
            "href=\"/server\"",
            "href=\"/\"",
            "href=\"/db\"",
            "href=\"/insert\"",
            "href=\"/query\"",
            "href=\"/users\"",
            "href=\"/roles\"",
            "href=\"/connections\"",
            "href=\"/cursors\"",
            "href=\"/profiler\"",
            "href=\"/oplog\"",
            "href=\"/logs\"",
            "href=\"/maintenance\"",
            "href=\"/backup\"",
        ] {
            assert!(html.contains(link), "{url} lacks {link}");
        }
    }
    // A collection's page links its indexes, explain, schema and geo pages.
    let html = app.handle(&authed("/db/shop/orders")).body_text();
    for link in [
        "href=\"/db/shop/orders/indexes\"",
        "href=\"/db/shop/orders/explain\"",
        "href=\"/db/shop/orders/schema\"",
        "href=\"/db/shop/orders/geo\"",
    ] {
        assert!(html.contains(link), "the collection page lacks {link}");
    }
}

#[test]
fn the_databases_page_lists_each_database_with_its_size() {
    let fake = Fake::with(&[
        ("shop", "orders", numbered(2)),
        ("zoo", "animals", numbered(1)),
    ]);
    let response = app(&fake).handle(&authed("/db"));
    assert_eq!(response.status, 200);
    let html = response.body_text();
    assert_chrome(&html);
    assert!(html.contains("<a href=\"/db/shop\">shop</a>"));
    assert!(html.contains("<a href=\"/db/zoo\">zoo</a>"));
    assert_eq!(html.matches("<td class=\"num\">4.0 KB</td>").count(), 2);
    // `/db/` is the same page.
    assert_eq!(app(&fake).handle(&authed("/db/")).status, 200);
}

#[test]
fn the_databases_page_says_when_there_are_none() {
    let fake = Fake::with(&[]);
    let html = app(&fake).handle(&authed("/db")).body_text();
    assert!(html.contains("<td colspan=\"2\" class=\"empty\">No databases.</td>"));
}

#[test]
fn the_collections_page_shows_figures_and_marks_what_has_none() {
    let fake = Fake::with(&[
        ("shop", "orders", numbered(1234)),
        ("shop", "capped", vec![]),
        ("shop", "a_view", vec![]),
        ("other", "elsewhere", numbered(1)),
    ]);
    let response = app(&fake).handle(&authed("/db/shop"));
    assert_eq!(response.status, 200);
    let html = response.body_text();
    assert_chrome(&html);
    assert!(html.contains("<h1>Collections in shop</h1>"));
    assert!(html.contains("<a href=\"/db/shop/orders\">orders</a>"));
    assert!(!html.contains("elsewhere"), "another database's collection");
    assert!(html.contains("<td class=\"num\">1,234</td>"));
    assert!(html.contains("<td class=\"num\">2.0 KB</td>"));
    assert!(html.contains("<td class=\"num\">1.5 KB</td>"));
    assert!(html.contains("<span class=\"badge\">capped</span>"));
    assert!(html.contains("<span class=\"badge\">view</span>"));
    // collStats refuses a view: its row has no figures, and says why,
    // rather than three zeros.
    assert_eq!(
        html.matches("title=\"Namespace is a view, not a collection\">—</td>")
            .count(),
        3
    );
    // In name order.
    let at = |name: &str| html.find(&format!(">{name}</a>")).unwrap();
    assert!(at("a_view") < at("capped") && at("capped") < at("orders"));
}

#[test]
fn a_database_with_no_collections_says_so() {
    let fake = Fake::with(&[]);
    let response = app(&fake).handle(&authed("/db/empty"));
    assert_eq!(response.status, 200);
    assert!(response
        .body_text()
        .contains("<td colspan=\"6\" class=\"empty\">No collections.</td>"));
}

/// The `cursor=` value of a page's "Next page" link, if it has one.
fn next_cursor(html: &str) -> Option<String> {
    let link = html.split("&cursor=").nth(1)?;
    Some(link.split('"').next().unwrap().to_string())
}

fn ids_on(html: &str) -> Vec<i32> {
    html.split("<td class=\"doc-id\">")
        .skip(1)
        .map(|rest| rest.split('<').next().unwrap().parse().unwrap())
        .collect()
}

#[test]
fn the_collection_page_pages_to_the_end_in_id_order() {
    let fake = Fake::with(&[("shop", "orders", numbered(23))]);
    let app = app(&fake);
    let mut url = "/db/shop/orders?page_size=10".to_string();
    let mut seen: Vec<i32> = Vec::new();
    let mut pages = 0;
    loop {
        let response = app.handle(&authed(&url));
        assert_eq!(response.status, 200, "{url}");
        let html = response.body_text();
        assert_chrome(&html);
        seen.extend(ids_on(&html));
        pages += 1;
        // Every page but the first offers the way back to it.
        assert_eq!(html.contains("← First page"), pages > 1, "{url}");
        match next_cursor(&html) {
            Some(cursor) => {
                url = format!("/db/shop/orders?page_size=10&cursor={cursor}");
            }
            None => break,
        }
        assert!(pages < 10, "the pages do not end");
    }
    assert_eq!(pages, 3);
    assert_eq!(seen, (1..=23).collect::<Vec<_>>());
    // Each page asked for one more document than it shows.
    let limits: Vec<i64> = fake
        .ran("find")
        .iter()
        .map(|f| f.get_i64("limit").unwrap())
        .collect();
    assert_eq!(limits, [11, 11, 11]);
    // And each took more than one batch from the server.
    assert!(fake.ran("getMore").len() >= 6);
}

#[test]
fn the_collection_page_sorts_descending_and_keeps_the_choice_in_its_links() {
    let fake = Fake::with(&[("shop", "orders", numbered(5))]);
    let app = app(&fake);
    let html = app
        .handle(&authed("/db/shop/orders?sort=desc&page_size=2"))
        .body_text();
    assert_eq!(ids_on(&html), [5, 4]);
    assert!(html.contains("<option value=\"desc\" selected>"));
    assert!(html.contains("?filter=&sort=desc&page_size=2&cursor="));
    let cursor = next_cursor(&html).unwrap();
    let html = app
        .handle(&authed(&format!(
            "/db/shop/orders?sort=desc&page_size=2&cursor={cursor}"
        )))
        .body_text();
    assert_eq!(ids_on(&html), [3, 2]);
}

#[test]
fn the_collection_page_applies_a_filter_and_carries_it_to_the_next_page() {
    let mut docs = numbered(6);
    for d in docs.iter_mut().take(4) {
        d.insert("kind", "a b&c");
    }
    let fake = Fake::with(&[("shop", "orders", docs)]);
    let app = app(&fake);
    let html = app
        .handle(&authed(
            "/db/shop/orders?page_size=3&filter=%7B%22kind%22%3A+%22a+b%26c%22%7D",
        ))
        .body_text();
    assert_eq!(ids_on(&html), [1, 2, 3]);
    // The filter is back in its box, escaped, and in the link, encoded.
    assert!(html.contains("{&quot;kind&quot;: &quot;a b&amp;c&quot;}</textarea>"));
    assert!(
        html.contains("?filter=%7B%22kind%22%3A%20%22a%20b%26c%22%7D&sort=asc&page_size=3&cursor=")
    );
    let cursor = next_cursor(&html).unwrap();
    let html = app
        .handle(&authed(&format!(
            "/db/shop/orders?page_size=3&filter=%7B%22kind%22%3A+%22a+b%26c%22%7D&cursor={cursor}"
        )))
        .body_text();
    assert_eq!(ids_on(&html), [4]);
}

#[test]
fn what_the_operator_typed_wrong_is_said_on_the_page() {
    let fake = Fake::with(&[("shop", "orders", numbered(3))]);
    let app = app(&fake);

    let bad_json = app.handle(&authed("/db/shop/orders?filter=%7Bnope"));
    assert_eq!(bad_json.status, 200);
    assert!(bad_json
        .body_text()
        .contains("<div class=\"error\">Filter is not valid JSON"));
    assert!(
        fake.ran("find").is_empty(),
        "a filter that does not parse ran"
    );

    let not_object = app
        .handle(&authed("/db/shop/orders?filter=%5B1%5D"))
        .body_text();
    assert!(not_object.contains("<div class=\"error\">Filter must be a JSON object.</div>"));

    let on_id = app
        .handle(&authed("/db/shop/orders?filter=%7B%22_id%22%3A1%7D"))
        .body_text();
    assert!(on_id.contains("filter must not include _id when using skip-ID pagination"));
    assert!(fake.ran("find").is_empty());

    // An edited cursor: said, and the first page shown.
    let bad_cursor = app
        .handle(&authed("/db/shop/orders?cursor=garbage"))
        .body_text();
    assert!(bad_cursor.contains("Invalid page cursor — restarting from the first page"));
    assert_eq!(ids_on(&bad_cursor), [1, 2, 3]);

    // No match is not an error.
    let none = app.handle(&authed(
        "/db/shop/orders?filter=%7B%22label%22%3A%22x%22%7D",
    ));
    assert_eq!(none.status, 200);
    assert!(none.body_text().contains("match the filter."));
    let empty = app.handle(&authed("/db/shop/nothing")).body_text();
    assert!(empty.contains("No documents in <code>shop.nothing</code>.</p>"));
}

#[test]
fn a_page_whose_next_id_no_token_can_carry_says_so_and_still_shows_its_rows() {
    // Sorted by the fake as strings; the page's last _id is a double.
    let fake = Arc::new(Fake::default());
    struct Doubles(Arc<Fake>);
    struct DoublesConnection;
    impl Connection for DoublesConnection {
        fn run_command(&self, _: &str, command: &Document) -> Result<Document, BackendError> {
            assert_eq!(command.iter().next().unwrap().0, "find");
            Ok(doc! {"cursor": {"id": 0_i64, "ns": "d.c", "firstBatch": [
            {"_id": 1.5}, {"_id": 2.5}, {"_id": 3.5}]}, "ok": 1.0})
        }
        fn another(&self) -> Arc<dyn Connection> {
            Arc::new(DoublesConnection)
        }
    }
    impl Backend for Doubles {
        fn connect(&self) -> Arc<dyn Connection> {
            Arc::new(DoublesConnection)
        }
        fn is_own_connection(&self, _connection_id: i64) -> bool {
            false
        }

        fn server_info(&self) -> ServerInfo {
            self.0.server_info()
        }

        fn history_record(&self, _: &str, _: &str, _: &str) -> Result<(), BackendError> {
            Ok(())
        }
        fn history_recent(&self, _: &str, _: usize) -> Result<Vec<HistoryEntry>, BackendError> {
            Ok(Vec::new())
        }
    }
    let app = App::new(TOKEN.to_string(), Arc::new(Doubles(fake))).unwrap();
    let response = app.handle(&authed("/db/d/c?page_size=2"));
    assert_eq!(response.status, 200);
    let html = response.body_text();
    assert!(html.contains("There are more documents, but no link to them: unsupported _id type"));
    assert_eq!(html.matches("<td class=\"doc-id\">").count(), 2);
    assert!(!html.contains("&cursor="));
    // A row whose _id has no token has no view, and no id attribute.
    assert!(!html.contains("hx-get"));
    assert!(!html.contains("id=\"row-"));
}

#[test]
fn the_document_view_is_a_modal_for_htmx_and_a_page_otherwise() {
    let fake = Fake::with(&[("shop", "orders", numbered(3))]);
    let app = app(&fake);
    let list = app.handle(&authed("/db/shop/orders")).body_text();
    // The row's View button names the document by its token.
    let link = hx_gets(&list)
        .into_iter()
        .filter(|link| !link.ends_with("/edit") && !link.ends_with("/delete-confirm"))
        .nth(1)
        .unwrap();
    let link = link.as_str();
    assert!(link.starts_with("/db/shop/orders/docs/"), "{link}");

    let modal = app.handle(&authed(link).with_header("HX-Request", "true"));
    assert_eq!(modal.status, 200);
    let html = modal.body_text();
    assert!(
        html.trim_start()
            .starts_with("<div\n  class=\"modal-overlay\""),
        "{html}"
    );
    assert!(
        !html.contains("<aside class=\"sidebar\">"),
        "a partial has no chrome"
    );
    assert!(html.contains("_id: <code>2</code>"));
    assert!(html.contains("&quot;label&quot;: &quot;row-2&quot;"));
    assert!(!html.contains("Delete") && !html.contains("Save"));

    let page = app.handle(&authed(link));
    assert_eq!(page.status, 200);
    let html = page.body_text();
    assert_chrome(&html);
    assert!(html.contains("<a href=\"/db/shop/orders\">orders</a>"));
    assert!(html.contains("&quot;label&quot;: &quot;row-2&quot;"));
}

#[test]
fn a_document_that_is_not_there_is_404() {
    let fake = Fake::with(&[("shop", "orders", numbered(3))]);
    let app = app(&fake);
    let missing = secantus_admin::pagination::encode_id(&Bson::Int32(99)).unwrap();
    for (url, says) in [
        (
            format!("/db/shop/orders/docs/{missing}"),
            "Document not found.",
        ),
        (
            "/db/shop/orders/docs/garbage".to_string(),
            "Bad document id token",
        ),
    ] {
        let response = app.handle(&authed(&url));
        assert_eq!(response.status, 404, "{url}");
        let html = response.body_text();
        assert_chrome(&html);
        assert!(html.contains(says), "{url}: {html}");
    }
}

#[test]
fn the_server_page_describes_the_server_it_runs_in() {
    let fake = Fake::with(&[]);
    let response = app(&fake).handle(&authed("/server"));
    assert_eq!(response.status, 200);
    let html = response.body_text();
    assert_chrome(&html);
    assert!(html.contains("class=\"nav-current\">Server</a>"));
    for (name, value) in [
        ("Address", "mongodb:&#x2f;&#x2f;127.0.0.1:27018"),
        ("SecantusDB version", "9.9.9-test"),
        ("MongoDB version it answers as", "8.2.11"),
        ("Storage path", "&#x2f;data&#x2f;&lt;store&gt;"),
        ("Storage engine", "wiredTiger"),
        ("Replica set", "secantus"),
        ("Access control", "off"),
        ("TLS", "off"),
        ("Host", "fakehost"),
        ("Process id", "4242"),
        ("Uptime", "3m 5s"),
    ] {
        let row = format!("<td>{name}</td>\n        <td><code>{value}</code></td>");
        assert!(html.contains(&row), "no row {name} = {value}");
    }
    // Nothing of the Python console's target switching.
    for gone in [
        "/server/switch",
        "/embedded/start",
        "Recently used",
        "<form",
    ] {
        assert!(!html.contains(gone), "{gone}");
    }
}

// -------------------------------------------------------------- escaping --

const HOSTILE_DB: &str = "<script>alert('db')</script>";
const HOSTILE_COLL: &str = "a\"b<img src=x onerror=alert(1)>/c?d#e&f";

fn assert_no_markup_from_names(html: &str) {
    for raw in ["<script>alert(", "<img src=x", "onerror=alert(1)>", "a\"b"] {
        assert!(!html.contains(raw), "{raw:?} reached the page unescaped");
    }
}

#[test]
fn a_hostile_database_or_collection_name_is_escaped_everywhere_it_appears() {
    let hostile_doc = doc! {
        "_id": "</pre><script>alert('id')</script>",
        "note": "</pre></script><script>alert('doc')</script>",
    };
    let fake = Fake::with(&[(HOSTILE_DB, HOSTILE_COLL, vec![hostile_doc])]);
    let app = app(&fake);
    let db = "%3Cscript%3Ealert%28%27db%27%29%3C%2Fscript%3E";
    let coll = "a%22b%3Cimg%20src%3Dx%20onerror%3Dalert%281%29%3E%2Fc%3Fd%23e%26f";

    // The list of databases: escaped as text, encoded as a link.
    let html = app.handle(&authed("/db")).body_text();
    assert_no_markup_from_names(&html);
    assert!(
        html.contains(&format!(
            "<a href=\"/db/{db}\">&lt;script&gt;alert(&#x27;db&#x27;)&lt;&#x2f;script&gt;</a>"
        )),
        "{html}"
    );

    // The database's page, reached by that link.
    let response = app.handle(&authed(&format!("/db/{db}")));
    assert_eq!(response.status, 200);
    let html = response.body_text();
    assert_no_markup_from_names(&html);
    assert!(
        html.contains(&format!("<a href=\"/db/{db}/{coll}\">")),
        "{html}"
    );
    // The link's one segment is the whole name, its slash included.
    assert_eq!(
        fake.ran("collStats")[0].get_str("collStats").unwrap(),
        HOSTILE_COLL
    );

    // The collection's page, reached by that link: title, breadcrumb, form
    // action, the row, its document and its View address.
    let response = app.handle(&authed(&format!("/db/{db}/{coll}")));
    assert_eq!(response.status, 200);
    let html = response.body_text();
    assert_no_markup_from_names(&html);
    assert!(!html.contains("<script>alert('id')"));
    assert!(!html.contains("<script>alert('doc')"));
    assert!(!html.contains("</pre><script>"));
    assert!(html.contains(&format!("action=\"/db/{db}/{coll}\"")));
    assert_eq!(fake.ran("find")[0].get_str("find").unwrap(), HOSTILE_COLL);
    assert!(html.contains("&lt;script&gt;alert(&#x27;doc&#x27;)"));

    // The document, as a modal and as a page.
    let link = html
        .split("hx-get=\"")
        .nth(1)
        .unwrap()
        .split('"')
        .next()
        .unwrap()
        .to_string();
    assert!(
        link.starts_with(&format!("/db/{db}/{coll}/docs/")),
        "{link}"
    );
    for request in [
        authed(&link),
        authed(&link).with_header("HX-Request", "true"),
    ] {
        let response = app.handle(&request);
        assert_eq!(response.status, 200);
        let html = response.body_text();
        assert_no_markup_from_names(&html);
        assert!(!html.contains("<script>alert('id')"));
        assert!(!html.contains("<script>alert('doc')"));
        assert!(html.contains("&lt;script&gt;alert(&#x27;id&#x27;)"));
    }
}

#[test]
fn hostile_text_in_an_error_or_a_query_parameter_is_escaped() {
    let fake = Fake::with(&[("shop", "orders", numbered(1))]);
    fake.fault(
        "listDatabases",
        Fault::Refuse("<script>alert('err')</script>"),
    );
    let app = app(&fake);
    let html = app.handle(&authed("/db")).body_text();
    assert!(!html.contains("<script>alert('err')"));
    assert!(html.contains("&lt;script&gt;alert(&#x27;err&#x27;)"));

    // A filter that closes its textarea, and a sort and page size that are
    // not what the form offers.
    let html = app
        .handle(&authed(
            "/db/shop/orders?filter=%3C%2Ftextarea%3E%3Cscript%3Ealert(1)%3C%2Fscript%3E\
             &sort=%22%3E%3Cscript%3E&page_size=%22%3E%3Cscript%3E",
        ))
        .body_text();
    assert!(!html.contains("</textarea><script>"));
    assert!(!html.contains("\"><script>"));
    assert!(html.contains("value=\"50\""));

    // A 404's address is not echoed at all.
    let html = app
        .handle(&authed("/%3Cscript%3Ealert(1)%3C%2Fscript%3E"))
        .body_text();
    assert!(!html.contains("alert(1)"));
}

// ---------------------------------------------------------------- errors --

#[test]
fn an_unknown_address_is_a_404_with_the_chrome() {
    let fake = Fake::with(&[]);
    let app = app(&fake);
    for url in [
        "/nope",
        "/db/a/b/c",
        "/db/a/b/docs",
        "/db/a/b/docs/t/more",
        "/server/switch",
        "/query/nothing",
        "/db/a/b/indexes/x/y/z",
        "/db//x",
        "/db/%ff",
        "/ws/metrics",
    ] {
        let response = app.handle(&authed(url));
        assert_eq!(response.status, 404, "{url}");
        assert_eq!(response.content_type, "text/html; charset=utf-8");
        let html = response.body_text();
        assert_chrome(&html);
        assert!(html.contains("<h1>Not found</h1>"), "{url}");
        assert!(html.contains("<div class=\"error\">There is no page at this address.</div>"));
    }
    assert!(fake.seen.lock().unwrap().is_empty(), "a 404 ran a command");
}

#[test]
fn a_method_that_is_not_a_read_is_405_where_nothing_is_written() {
    let fake = Fake::with(&[("shop", "orders", numbered(1))]);
    let app = app(&fake);
    for method in ["POST", "PUT", "DELETE", "PATCH"] {
        for url in [
            "/db/shop/orders",
            "/db",
            "/server",
            "/no/such/address",
            "/static/css/admin.css",
        ] {
            let request = Request::new(method, url).with_header("X-Admin-Token", TOKEN);
            let response = app.handle(&request);
            assert_eq!(response.status, 405, "{method} {url}");
            assert_eq!(response.header("Allow"), Some("GET, HEAD"));
            assert_chrome(&response.body_text());
        }
    }
    assert!(
        fake.seen.lock().unwrap().is_empty(),
        "a refused method ran a command"
    );
    // HEAD is a read.
    let head = Request::new("HEAD", "/db").with_header("X-Admin-Token", TOKEN);
    assert_eq!(app.handle(&head).status, 200);
}

#[test]
fn a_command_the_server_refuses_is_shown_on_its_page_with_a_502() {
    let fake = Fake::with(&[("shop", "orders", numbered(1))]);
    let app = app(&fake);
    for (command, url, says) in [
        (
            "listDatabases",
            "/db",
            "Could not list databases: the disk is on fire",
        ),
        (
            "listCollections",
            "/db/shop",
            "<div class=\"error\">the disk is on fire</div>",
        ),
        (
            "find",
            "/db/shop/orders",
            "<div class=\"error\">the disk is on fire</div>",
        ),
        (
            "serverStatus",
            "/",
            "Could not read the server's status: the disk is on fire",
        ),
        (
            "serverStatus",
            "/server",
            "serverStatus: the disk is on fire",
        ),
        ("buildInfo", "/server", "buildInfo: the disk is on fire"),
    ] {
        fake.faults.lock().unwrap().clear();
        fake.fault(command, Fault::Refuse("the disk is on fire"));
        let response = app.handle(&authed(url));
        assert_eq!(response.status, 502, "{url}");
        let html = response.body_text();
        assert_chrome(&html);
        assert!(html.contains(says), "{url}: {html}");
    }
    // The document view has no page to show it on: the error page.
    fake.faults.lock().unwrap().clear();
    let token = secantus_admin::pagination::encode_id(&Bson::Int32(1)).unwrap();
    fake.fault("find", Fault::Refuse("the disk is on fire"));
    let response = app.handle(&authed(&format!("/db/shop/orders/docs/{token}")));
    assert_eq!(response.status, 502);
    assert!(response
        .body_text()
        .contains("<div class=\"error\">the disk is on fire</div>"));
}

#[test]
fn a_backend_failure_is_the_error_page_with_a_500() {
    let fake = Fake::with(&[("shop", "orders", numbered(1))]);
    let app = app(&fake);
    for (command, url) in [
        ("listDatabases", "/db"),
        ("listCollections", "/db/shop"),
        ("collStats", "/db/shop"),
        ("find", "/db/shop/orders"),
        ("serverStatus", "/"),
        ("buildInfo", "/server"),
    ] {
        fake.faults.lock().unwrap().clear();
        fake.fault(command, Fault::Unreachable("the store is closed"));
        let response = app.handle(&authed(url));
        assert_eq!(response.status, 500, "{url}");
        assert_eq!(response.content_type, "text/html; charset=utf-8");
        let html = response.body_text();
        assert_chrome(&html);
        assert!(html.contains("<h1>Error</h1>"), "{url}");
        assert!(html.contains("the store is closed"), "{url}: {html}");
        assert!(html.contains("href=\"/\">Dashboard</a>"), "a way back");
    }
}

#[test]
fn a_reply_of_the_wrong_shape_is_an_error_not_an_empty_page() {
    struct Shapeless;
    impl Connection for Shapeless {
        fn run_command(&self, _: &str, _: &Document) -> Result<Document, BackendError> {
            Ok(doc! {"ok": 1.0})
        }
        fn another(&self) -> Arc<dyn Connection> {
            Arc::new(Shapeless)
        }
    }
    impl Backend for Shapeless {
        fn connect(&self) -> Arc<dyn Connection> {
            Arc::new(Shapeless)
        }
        fn is_own_connection(&self, _connection_id: i64) -> bool {
            false
        }

        fn server_info(&self) -> ServerInfo {
            Fake::default().server_info()
        }

        fn history_record(&self, _: &str, _: &str, _: &str) -> Result<(), BackendError> {
            Ok(())
        }
        fn history_recent(&self, _: &str, _: usize) -> Result<Vec<HistoryEntry>, BackendError> {
            Ok(Vec::new())
        }
    }
    let app = App::new(TOKEN.to_string(), Arc::new(Shapeless)).unwrap();
    for url in ["/db", "/db/shop", "/db/shop/orders"] {
        let response = app.handle(&authed(url));
        assert_eq!(response.status, 500, "{url}");
        assert!(
            response
                .body_text()
                .contains("unexpected reply from the server"),
            "{url}"
        );
    }
}

#[test]
fn a_handler_that_panics_is_a_500_and_the_console_goes_on() {
    let fake = Fake::with(&[("shop", "orders", numbered(1))]);
    fake.fault("listDatabases", Fault::Panic);
    let app = app(&fake);
    let response = app.handle(&authed("/db"));
    assert_eq!(response.status, 500);
    assert!(response.body_text().contains("the handler panicked"));
    assert_eq!(app.handle(&authed("/db/shop")).status, 200);
}

// ------------------------------------------------------------- the socket --

/// One HTTP/1.1 exchange on a new connection: the status and the raw reply.
fn exchange(address: std::net::SocketAddr, request: &str) -> (u16, String) {
    let mut stream = TcpStream::connect(address).unwrap();
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(10)))
        .unwrap();
    stream.write_all(request.as_bytes()).unwrap();
    let mut reply = Vec::new();
    stream.read_to_end(&mut reply).unwrap();
    let reply = String::from_utf8_lossy(&reply).into_owned();
    let status = reply
        .split_whitespace()
        .nth(1)
        .unwrap_or_else(|| panic!("no status line in {reply:?}"))
        .parse()
        .unwrap();
    (status, reply)
}

fn get(address: std::net::SocketAddr, url: &str, extra: &str) -> (u16, String) {
    exchange(
        address,
        &format!("GET {url} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n{extra}\r\n"),
    )
}

/// A browser opens six connections at once and keeps them. With
/// `tiny_http` 0.12 two connections arriving together could both be handed
/// to one pool thread, and the second was answered only when some other
/// connection closed: here, one of these answers took the whole hold
/// (3.011 s of 3 s, measured 2026-12-20), and a page's script stalled in
/// CI's Chromium. Every connection has a thread of its own now.
#[test]
fn connections_opened_together_and_kept_open_are_each_answered_at_once() {
    let fake = Fake::with(&[]);
    let mut server = AdminServer::start(&AdminOptions::default(), fake.clone()).unwrap();
    let address = server.address();
    for _round in 0..5 {
        let started = std::time::Instant::now();
        let waits: Vec<_> = (0..8)
            .map(|_| {
                std::thread::spawn(move || {
                    let began = std::time::Instant::now();
                    let mut stream = TcpStream::connect(address).unwrap();
                    stream
                        .set_read_timeout(Some(std::time::Duration::from_secs(10)))
                        .unwrap();
                    stream
                        .write_all(
                            format!("GET /healthz HTTP/1.1\r\nHost: {address}\r\n\r\n").as_bytes(),
                        )
                        .unwrap();
                    let mut first = [0u8; 12];
                    stream.read_exact(&mut first).unwrap();
                    assert_eq!(&first, b"HTTP/1.1 200");
                    let waited = began.elapsed();
                    // Kept open, as a browser keeps one, well past the answer.
                    std::thread::sleep(std::time::Duration::from_millis(1500));
                    waited
                })
            })
            .collect();
        for wait in waits {
            let waited = wait.join().unwrap();
            assert!(
                waited < std::time::Duration::from_millis(1000),
                "an answer took {waited:?}: it waited for another connection to close"
            );
        }
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
    }
    server.stop();
}

/// A connection that is opened and says nothing (a browser's spare one)
/// holds no one else up, and does not hold `stop` up either.
#[test]
fn a_silent_connection_holds_up_neither_the_others_nor_the_stop() {
    let fake = Fake::with(&[]);
    let mut server = AdminServer::start(&AdminOptions::default(), fake.clone()).unwrap();
    let address = server.address();
    let silent: Vec<_> = (0..6)
        .map(|_| TcpStream::connect(address).unwrap())
        .collect();
    for _ in 0..3 {
        assert_eq!(get(address, "/healthz", "").0, 200);
    }
    let began = std::time::Instant::now();
    server.stop();
    assert!(
        began.elapsed() < std::time::Duration::from_secs(5),
        "{:?}",
        began.elapsed()
    );
    drop(silent);
}

#[test]
fn a_request_the_listener_cannot_read_is_refused_and_never_reaches_a_page() {
    let fake = Fake::with(&[]);
    let mut server =
        AdminServer::start_with_token(&AdminOptions::default(), fake.clone(), TOKEN.to_string())
            .unwrap();
    let address = server.address();
    let host = format!("Host: {address}\r\n");
    let auth = format!("X-Admin-Token: {TOKEN}\r\n");
    let cases: Vec<(String, u16)> = vec![
        ("nonsense\r\n\r\n".to_string(), 400),
        (format!("GET /healthz HTTP/1.1 extra\r\n{host}\r\n"), 400),
        (format!("GET healthz HTTP/1.1\r\n{host}\r\n"), 400),
        (format!("GET /healthz HTTP/2.0\r\n{host}\r\n"), 505),
        // A header with no colon, a folded one, a space before the colon.
        (format!("GET /healthz HTTP/1.1\r\n{host}broken\r\n\r\n"), 400),
        (format!("GET /healthz HTTP/1.1\r\n{host}X-A: 1\r\n folded\r\n\r\n"), 400),
        (format!("GET /healthz HTTP/1.1\r\n{host}X-A : 1\r\n\r\n"), 400),
        // Two readers of these would disagree about where the body ends.
        (
            format!("POST /insert HTTP/1.1\r\n{host}{auth}Transfer-Encoding: chunked\r\n\r\n0\r\n\r\n"),
            501,
        ),
        (
            format!("POST /insert HTTP/1.1\r\n{host}{auth}Content-Length: 1\r\nContent-Length: 2\r\n\r\nab"),
            400,
        ),
        (
            format!("POST /insert HTTP/1.1\r\n{host}{auth}Content-Length: +1\r\n\r\na"),
            400,
        ),
        (
            format!("POST /insert HTTP/1.1\r\n{host}{auth}Content-Length: 99999999999999999999999\r\n\r\n"),
            413,
        ),
        (
            format!("GET /healthz HTTP/1.1\r\n{host}X-Big: {}\r\n\r\n", "a".repeat(70 * 1024)),
            431,
        ),
    ];
    for (request, expected) in cases {
        let (status, reply) = exchange(address, &request);
        assert_eq!(
            status,
            expected,
            "{:?} -> {reply:?}",
            &request[..request.len().min(80)]
        );
        assert!(reply.contains("\r\nConnection: close\r\n"), "{reply:?}");
    }
    assert_eq!(stored(&fake, "shop", "big"), Vec::<Document>::new());
    server.stop();
}

#[test]
fn the_listener_answers_one_request_a_connection_and_a_head_without_a_body() {
    let fake = Fake::with(&[]);
    let mut server = AdminServer::start(&AdminOptions::default(), fake.clone()).unwrap();
    let address = server.address();
    // Two requests sent at once: the first is answered, and the reply says
    // the connection is closing, so a client sends the second again.
    let one = format!("GET /healthz HTTP/1.1\r\nHost: {address}\r\n\r\n");
    let (status, reply) = exchange(address, &format!("{one}{one}"));
    assert_eq!(status, 200);
    assert_eq!(reply.matches("HTTP/1.1 ").count(), 1, "{reply:?}");
    assert!(reply.contains("\r\nConnection: close\r\n"));

    let (_, whole) = get(address, "/healthz", "");
    let body = whole.split_once("\r\n\r\n").unwrap().1;
    assert!(!body.is_empty());
    let (status, head) = exchange(
        address,
        &format!("HEAD /healthz HTTP/1.1\r\nHost: {address}\r\n\r\n"),
    );
    assert_eq!(status, 200);
    let (headers, nothing) = head.split_once("\r\n\r\n").unwrap();
    assert_eq!(nothing, "");
    assert!(
        headers.contains(&format!("\r\nContent-Length: {}\r\n", body.len())),
        "{headers}"
    );

    // A client that waits to be told to send its body is told.
    let mut stream = TcpStream::connect(address).unwrap();
    stream
        .set_read_timeout(Some(std::time::Duration::from_secs(10)))
        .unwrap();
    stream
        .write_all(
            format!(
                "POST /login HTTP/1.1\r\nHost: {address}\r\nExpect: 100-continue\r\n\
                 Content-Length: 3\r\n\r\n"
            )
            .as_bytes(),
        )
        .unwrap();
    let mut go = [0u8; 25];
    stream.read_exact(&mut go).unwrap();
    assert_eq!(&go, b"HTTP/1.1 100 Continue\r\n\r\n");
    stream.write_all(b"a=b").unwrap();
    let mut rest = String::new();
    stream.read_to_string(&mut rest).unwrap();
    assert!(rest.starts_with("HTTP/1.1 4"), "{rest:?}");
    server.stop();
}

#[test]
fn the_listener_serves_the_console_over_http_and_stops() {
    let fake = Fake::with(&[("shop", "orders", numbered(2))]);
    let mut server = AdminServer::start(&AdminOptions::default(), fake.clone()).unwrap();
    let address = server.address();
    assert!(address.ip().is_loopback(), "{address}");
    assert_ne!(address.port(), 0);
    let token = server.token().to_string();
    assert_eq!(token.len(), 43, "256 bits, base64");
    assert_eq!(server.url(), format!("http://{address}/?t={token}"));

    let (status, reply) = get(address, "/", "");
    assert_eq!(status, 401, "{reply}");
    assert!(reply.ends_with(r#"{"error":"missing or invalid admin token"}"#));

    let (status, reply) = get(address, &format!("/?t={token}"), "");
    assert_eq!(status, 200);
    let lower = reply.to_ascii_lowercase();
    assert!(
        lower.contains("content-type: text/html; charset=utf-8"),
        "{reply}"
    );
    assert!(lower.contains(&format!(
        "set-cookie: secantus-admin-token={}; httponly; path=/; samesite=strict",
        token.to_ascii_lowercase()
    )));
    assert!(reply.contains("<h1>Dashboard</h1>"));

    let cookie = format!("Cookie: secantus-admin-token={token}\r\n");
    let (status, reply) = get(address, "/db/shop/orders", &cookie);
    assert_eq!(status, 200);
    assert!(reply.contains("row-2"));
    assert!(!reply.to_ascii_lowercase().contains("set-cookie"));

    let (status, _) = get(address, "/db", &format!("X-Admin-Token: {token}\r\n"));
    assert_eq!(status, 200);
    let (status, reply) = get(address, "/healthz", "");
    assert_eq!(status, 200);
    assert!(reply.contains("\"version\":\"9.9.9-test\""));
    let (status, _) = get(address, "/static/css/admin.css", "");
    assert_eq!(status, 200);

    // HEAD: the headers, and no body.
    let (status, reply) = exchange(
        address,
        &format!("HEAD /db HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n{cookie}\r\n"),
    );
    assert_eq!(status, 200);
    assert!(!reply.contains("<html"), "{reply}");

    server.stop();
    assert!(
        TcpStream::connect(address).is_err(),
        "still listening after stop"
    );
    // Nothing of the console holds the backend any more.
    drop(server);
    assert_eq!(Arc::strong_count(&fake), 1);
}

#[test]
fn each_launch_has_its_own_token_and_the_port_it_was_given() {
    let fake = Fake::with(&[]);
    let a = AdminServer::start(&AdminOptions::default(), fake.clone()).unwrap();
    let b = AdminServer::start(&AdminOptions::default(), fake.clone()).unwrap();
    assert_ne!(a.token(), b.token());
    assert_ne!(a.address().port(), b.address().port());
    // One launch's token does not open the other.
    let (status, _) = get(b.address(), &format!("/?t={}", a.token()), "");
    assert_eq!(status, 401);
    // A port already taken is an error, not a console on some other port.
    let taken = AdminOptions {
        bind: "127.0.0.1".to_string(),
        port: a.address().port(),
    };
    assert!(AdminServer::start(&taken, fake.clone()).is_err());
}

// ----------------------------------------------------------------- login --
//
// A server with access control: the token opens the port and nothing more.
// Behind it the console asks for a database user, the server (here the
// fake, running the real SCRAM server side) checks the password, and each
// page runs on that user's connection.

const TOKEN_COOKIE: &str = "secantus-admin-token=test-token";
const SESSION: &str = "secantus-admin-session";

fn shop_and_hr() -> Arc<Fake> {
    Fake::with_auth(&[
        ("hr", "people", numbered(2)),
        ("shop", "orders", numbered(3)),
    ])
}

/// A login as a browser makes it: the page's form, hidden token field
/// included, with the token cookie.
fn login_request(user: &str, password: &str) -> Request {
    Request::post(
        "/login",
        &[
            ("admin_token", TOKEN),
            ("user", user),
            ("password", password),
            ("db", "admin"),
        ],
    )
    .with_header("Cookie", TOKEN_COOKIE)
}

/// The session id a reply's `Set-Cookie` carries.
fn session_id(response: &Response) -> Option<String> {
    response
        .headers
        .iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("Set-Cookie"))
        .find_map(|(_, value)| value.strip_prefix(&format!("{SESSION}=")))
        .map(|rest| rest.split(';').next().unwrap().to_string())
        .filter(|id| !id.is_empty())
}

/// Log in, and the session's id.
fn log_in(app: &App, user: &str, password: &str) -> String {
    let response = app.handle(&login_request(user, password));
    assert_eq!(response.status, 303, "{}", response.body_text());
    assert_eq!(response.header("Location"), Some("/"));
    session_id(&response).expect("a session cookie")
}

/// A `GET` from a browser that holds the token and the session `id`.
fn visit(url: &str, id: &str) -> Request {
    Request::get(url).with_header("Cookie", &format!("{TOKEN_COOKIE}; {SESSION}={id}"))
}

#[test]
fn a_server_without_access_control_has_no_login() {
    let fake = Fake::with(&[("shop", "orders", numbered(2))]);
    let app = app(&fake);
    for request in [authed("/login"), login_request("root", "root-pw")] {
        let response = app.handle(&request);
        assert_eq!(response.status, 303, "{}", request.method);
        assert_eq!(response.header("Location"), Some("/"));
        assert_eq!(session_id(&response), None);
    }
    let page = app.handle(&authed("/db")).body_text();
    assert!(page.contains("<a href=\"/db/shop\">shop</a>"));
    assert!(!page.contains("Log out") && !page.contains("/logout"));
    assert_eq!(app.sessions(), 0);
    // One connection, the console's own, and no SCRAM on it.
    assert_eq!(*fake.connections.lock().unwrap(), 1);
    assert!(fake.ran("saslStart").is_empty());
}

#[test]
fn with_access_control_the_token_alone_gets_the_login_page_and_no_data() {
    let fake = shop_and_hr();
    let app = app(&fake);
    for url in [
        "/",
        "/db",
        "/db/shop",
        "/db/shop/orders",
        "/server",
        "/nope",
    ] {
        let response = app.handle(&authed(url));
        assert_eq!(response.status, 303, "{url}");
        assert_eq!(response.header("Location"), Some("/login"), "{url}");
        assert_eq!(response.body_text(), "", "{url}");
        // htmx would put a followed redirect's page inside an element.
        let partial = app.handle(&authed(url).with_header("HX-Request", "true"));
        assert_eq!(partial.status, 401, "{url}");
        assert_eq!(partial.header("HX-Redirect"), Some("/login"), "{url}");
        assert_eq!(partial.body_text(), "", "{url}");
    }
    // A session id that is not one is no session.
    let stale = app.handle(&visit("/db", "not-a-session"));
    assert_eq!(stale.header("Location"), Some("/login"));
    assert!(
        fake.seen.lock().unwrap().is_empty(),
        "a request with no session ran a command"
    );

    let form = app.handle(&authed("/login"));
    assert_eq!(form.status, 200);
    let html = form.body_text();
    assert_chrome(&html);
    assert!(html.contains("<h1>Log in</h1>"));
    assert!(html.contains(r#"<form method="post" action="/login""#));
    assert!(html.contains(r#"<input type="hidden" name="admin_token" value="test-token" />"#));
    assert!(html.contains(r#"name="user""#) && html.contains(r#"type="password" name="password""#));
    assert!(html.contains(r#"name="db" value="admin""#));
    assert!(html.contains("A session ends after 30 minutes without use"));
    // No page is linked from it: each would lead back here.
    assert!(!html.contains("<a href=\"/db\"") && !html.contains("<a href=\"/\""));
    assert!(html.contains(r#"title="Log in first">Databases</span>"#));
    assert!(!html.contains("Log out"));

    // The token still guards the login page itself, and the open paths
    // stay open.
    assert_eq!(app.handle(&Request::get("/login")).status, 401);
    assert_eq!(app.handle(&Request::get("/healthz")).status, 200);
    assert_eq!(
        app.handle(&Request::get("/static/css/admin.css")).status,
        200
    );
    // And a session without the token is not let in by the gate.
    let id = log_in(&app, "root", "root-pw");
    let no_token = Request::get("/db").with_header("Cookie", &format!("{SESSION}={id}"));
    assert_eq!(app.handle(&no_token).status, 401);
}

#[test]
fn a_wrong_password_and_an_unknown_user_get_the_same_refusal() {
    let fake = shop_and_hr();
    let app = app(&fake);
    // A form with no name is not a login attempt.
    let no_name = app.handle(&login_request("", "x"));
    assert_eq!(no_name.status, 400);
    assert!(no_name.body_text().contains("Enter a user name."));
    assert!(fake.ran("saslStart").is_empty());

    let wrong = app.handle(&login_request("root", "not-the-pw"));
    let unknown = app.handle(&login_request("nobody", "not-the-pw"));
    for response in [&wrong, &unknown] {
        assert_eq!(response.status, 401);
        assert_eq!(session_id(response), None);
        let html = response.body_text();
        assert_chrome(&html);
        assert!(html.contains(r#"<div class="error">Authentication failed.</div>"#));
        assert!(!html.contains("not-the-pw"), "the password is on the page");
        assert!(html.contains(r#"type="password" name="password" autocomplete"#));
    }
    // Nothing but the name that was typed tells the two apart.
    assert_eq!(
        wrong.body_text(),
        unknown.body_text().replace("nobody", "root")
    );
    // A user of another database is not this one.
    let other_db = Request::post(
        "/login",
        &[
            ("admin_token", TOKEN),
            ("user", "root"),
            ("password", "root-pw"),
            ("db", "shop"),
        ],
    )
    .with_header("Cookie", TOKEN_COOKIE);
    assert_eq!(app.handle(&other_db).status, 401);
    assert_eq!(app.sessions(), 0);
    assert!(fake.ran("find").is_empty() && fake.ran("listDatabases").is_empty());
}

#[test]
fn a_root_user_logs_in_and_sees_everything() {
    let fake = shop_and_hr();
    let app = app(&fake);
    let response = app.handle(&login_request("root", "root-pw"));
    assert_eq!(response.status, 303);
    let id = session_id(&response).unwrap();
    assert_eq!(id.len(), 43, "256 bits from the OS, base64");
    assert_eq!(
        response.header("Set-Cookie"),
        Some(format!("{SESSION}={id}; HttpOnly; Path=/; SameSite=Strict").as_str())
    );
    assert_eq!(app.sessions(), 1);
    // The conversation was the server's: both steps, on a connection of
    // the session's own.
    assert_eq!(fake.ran("saslStart").len(), 1);
    assert_eq!(fake.ran("saslContinue").len(), 1);
    assert_eq!(*fake.connections.lock().unwrap(), 2);

    let databases = app.handle(&visit("/db", &id));
    assert_eq!(databases.status, 200);
    let html = databases.body_text();
    assert!(html.contains("<a href=\"/db/hr\">hr</a>"));
    assert!(html.contains("<a href=\"/db/shop\">shop</a>"));
    // The header says who, and offers the way out, token in its form.
    assert!(html.contains("<span title=\"Signed in as this database user\">root@admin</span>"));
    assert!(html.contains(r#"<form method="post" action="/logout""#));
    assert!(html.contains(r#"<input type="hidden" name="admin_token" value="test-token" />"#));
    assert!(
        html.contains("<a href=\"/db\""),
        "the sidebar is linked again"
    );
    for url in ["/", "/db/hr", "/db/hr/people", "/db/shop/orders", "/server"] {
        assert_eq!(app.handle(&visit(url, &id)).status, 200, "{url}");
    }
    // Logged in, the login page has nothing to ask.
    let again = app.handle(&visit("/login", &id));
    assert_eq!((again.status, again.header("Location")), (303, Some("/")));
}

#[test]
fn a_user_sees_what_the_server_allows_and_a_403_for_the_rest() {
    let fake = shop_and_hr();
    let app = app(&fake);
    let id = log_in(&app, "reader", "reader-pw");

    // listDatabases answers a user with the databases it may see.
    let databases = app.handle(&visit("/db", &id));
    assert_eq!(databases.status, 200);
    let html = databases.body_text();
    assert!(html.contains("<a href=\"/db/shop\">shop</a>"));
    assert!(!html.contains("/db/hr"), "{html}");
    assert!(html.contains("reader@admin"));

    assert_eq!(app.handle(&visit("/db/shop", &id)).status, 200);
    let orders = app.handle(&visit("/db/shop/orders", &id));
    assert_eq!(orders.status, 200);
    assert!(orders.body_text().contains("row-3"));

    // Another database's pages: the server's refusal, in its words, on
    // the page, in the chrome, with a 403.
    let refusal = "not authorized on hr to execute command { listCollections: 1 }";
    let collections = app.handle(&visit("/db/hr", &id));
    assert_eq!(collections.status, 403);
    let html = collections.body_text();
    assert_chrome(&html);
    assert!(html.contains("<h1>Collections in hr</h1>"));
    assert!(
        html.contains(&format!("<div class=\"error\">{refusal}</div>")),
        "{html}"
    );
    assert!(html.contains("reader@admin") && html.contains("<a href=\"/db\""));

    let people = app.handle(&visit("/db/hr/people", &id));
    assert_eq!(people.status, 403);
    let html = people.body_text();
    assert_chrome(&html);
    assert!(html.contains("not authorized on hr to execute command { find: 1 }"));
    assert!(!html.contains("row-1"), "a refused page showed documents");

    let token = secantus_admin::pagination::encode_id(&Bson::Int32(1)).unwrap();
    for request in [
        visit(&format!("/db/hr/people/docs/{token}"), &id),
        visit(&format!("/db/hr/people/docs/{token}"), &id).with_header("HX-Request", "true"),
    ] {
        let document = app.handle(&request);
        assert_eq!(document.status, 403);
        assert!(document.body_text().contains("not authorized on hr"));
        assert!(!document.body_text().contains("row-1"));
    }

    // The dashboard and the server page need serverStatus, which this
    // user may not run: said so, not shown as zeros with a 200.
    let dashboard = app.handle(&visit("/", &id));
    assert_eq!(dashboard.status, 403);
    assert!(dashboard
        .body_text()
        .contains("not authorized on admin to execute command { serverStatus: 1 }"));
    let server = app.handle(&visit("/server", &id));
    assert_eq!(server.status, 403);
    assert!(server
        .body_text()
        .contains("serverStatus: not authorized on admin"));
}

#[test]
fn two_sessions_are_two_users_on_two_connections() {
    let fake = shop_and_hr();
    let app = app(&fake);
    let reader = log_in(&app, "reader", "reader-pw");
    let root = log_in(&app, "root", "root-pw");
    assert_ne!(reader, root);
    assert_eq!(app.sessions(), 2);
    // Interleaved: neither becomes the other.
    for _ in 0..2 {
        assert_eq!(app.handle(&visit("/db/hr", &reader)).status, 403);
        assert_eq!(app.handle(&visit("/db/hr", &root)).status, 200);
    }
    assert!(app
        .handle(&visit("/db", &root))
        .body_text()
        .contains("root@admin"));
    assert!(app
        .handle(&visit("/db", &reader))
        .body_text()
        .contains("reader@admin"));

    // The same browser logging in again leaves its old session.
    let again = app.handle(
        &login_request("reader", "reader-pw")
            .with_header("Cookie", &format!("{TOKEN_COOKIE}; {SESSION}={root}")),
    );
    let newer = session_id(&again).unwrap();
    assert_eq!(app.sessions(), 2);
    assert_eq!(app.handle(&visit("/db", &root)).status, 303);
    assert_eq!(app.handle(&visit("/db/hr", &newer)).status, 403);
}

#[test]
fn logging_out_ends_the_session() {
    let fake = shop_and_hr();
    let app = app(&fake);
    let id = log_in(&app, "root", "root-pw");
    assert_eq!(app.handle(&visit("/db", &id)).status, 200);

    let out = app.handle(
        &Request::post("/logout", &[("admin_token", TOKEN)])
            .with_header("Cookie", &format!("{TOKEN_COOKIE}; {SESSION}={id}")),
    );
    assert_eq!((out.status, out.header("Location")), (303, Some("/login")));
    assert_eq!(
        out.header("Set-Cookie"),
        Some("secantus-admin-session=; Max-Age=0; HttpOnly; Path=/; SameSite=Strict")
    );
    assert_eq!(app.sessions(), 0);
    // The id the browser held opens nothing now.
    let after = app.handle(&visit("/db", &id));
    assert_eq!(
        (after.status, after.header("Location")),
        (303, Some("/login"))
    );
    // Logging out twice, or with no session, is not an error.
    let out = app.handle(
        &Request::post("/logout", &[("admin_token", TOKEN)]).with_header("Cookie", TOKEN_COOKIE),
    );
    assert_eq!(out.status, 303);
}

#[test]
fn a_post_that_carries_only_cookies_is_refused() {
    let fake = shop_and_hr();
    let app = app(&fake);
    let id = log_in(&app, "root", "root-pw");
    let cookies = format!("{TOKEN_COOKIE}; {SESSION}={id}");
    let ran_before = fake.ran("saslStart").len();

    // What another site's form, submitted in the operator's browser, would
    // send: the right fields and the browser's cookies, without the token.
    let forged_login = Request::post(
        "/login",
        &[
            ("user", "reader"),
            ("password", "reader-pw"),
            ("db", "admin"),
        ],
    )
    .with_header("Cookie", &cookies);
    let forged_logout = Request::post("/logout", &[]).with_header("Cookie", &cookies);
    // The token in the URL is not the token in the form either.
    let by_query = Request::post("/logout?t=test-token", &[]).with_header("Cookie", &cookies);
    let wrong_token =
        Request::post("/logout", &[("admin_token", "guess")]).with_header("Cookie", &cookies);
    // And with the token, a request the browser says is another site's.
    let cross_site = Request::post("/logout", &[("admin_token", TOKEN)])
        .with_header("Cookie", &cookies)
        .with_header("Sec-Fetch-Site", "cross-site");
    let other_origin = Request::post("/logout", &[("admin_token", TOKEN)])
        .with_header("Cookie", &cookies)
        .with_header("Host", "127.0.0.1:8081")
        .with_header("Origin", "http://evil.example");
    for (what, request) in [
        ("login", forged_login),
        ("logout", forged_logout),
        ("?t=", by_query),
        ("wrong token", wrong_token),
        ("cross-site", cross_site),
        ("origin", other_origin),
    ] {
        let response = app.handle(&request);
        assert_eq!(response.status, 403, "{what}");
        assert!(
            response.body_text().contains("This request was refused"),
            "{what}"
        );
        assert_eq!(session_id(&response), None, "{what}");
        assert_eq!(response.header("Set-Cookie"), None, "{what}");
    }
    // Nothing happened: no login was tried, and the session is alive.
    assert_eq!(fake.ran("saslStart").len(), ran_before);
    assert_eq!(app.sessions(), 1);
    assert_eq!(app.handle(&visit("/db", &id)).status, 200);

    // The same from the page (its hidden field), or from a script (the
    // header), goes through.
    let by_header = Request::post("/logout", &[])
        .with_header("Cookie", &cookies)
        .with_header("X-Admin-Token", TOKEN)
        .with_header("Host", "127.0.0.1:8081")
        .with_header("Origin", "http://127.0.0.1:8081")
        .with_header("Sec-Fetch-Site", "same-origin");
    assert_eq!(app.handle(&by_header).status, 303);
    assert_eq!(app.sessions(), 0);
}

#[test]
fn a_session_ends_when_idle_and_the_number_of_sessions_is_capped() {
    let fake = shop_and_hr();
    let idle = std::time::Duration::from_millis(300);
    let app = App::with_session_limits(TOKEN.to_string(), fake.clone(), idle, 2).unwrap();
    let first = log_in(&app, "root", "root-pw");
    assert_eq!(app.handle(&visit("/db", &first)).status, 200);
    std::thread::sleep(idle + std::time::Duration::from_millis(100));
    let late = app.handle(&visit("/db", &first));
    assert_eq!(
        (late.status, late.header("Location")),
        (303, Some("/login"))
    );
    assert_eq!(app.sessions(), 0);

    // Three logins where two fit: the one used longest ago makes room.
    let long = std::time::Duration::from_secs(3600);
    let app = App::with_session_limits(TOKEN.to_string(), fake.clone(), long, 2).unwrap();
    let a = log_in(&app, "root", "root-pw");
    std::thread::sleep(std::time::Duration::from_millis(5));
    let b = log_in(&app, "reader", "reader-pw");
    std::thread::sleep(std::time::Duration::from_millis(5));
    assert_eq!(app.handle(&visit("/db", &a)).status, 200);
    std::thread::sleep(std::time::Duration::from_millis(5));
    let c = log_in(&app, "root", "root-pw");
    assert_eq!(app.sessions(), 2);
    assert_eq!(app.handle(&visit("/db", &b)).status, 303);
    assert_eq!(app.handle(&visit("/db", &a)).status, 200);
    assert_eq!(app.handle(&visit("/db", &c)).status, 200);
}

#[test]
fn repeated_failed_logins_from_an_address_are_made_to_wait() {
    let fake = shop_and_hr();
    let app = app(&fake);
    let here: std::net::IpAddr = "192.0.2.7".parse().unwrap();
    let elsewhere: std::net::IpAddr = "192.0.2.8".parse().unwrap();
    for _ in 0..3 {
        let response = app.handle(&login_request("root", "guess").with_remote(here));
        assert_eq!(response.status, 401);
    }
    let tried = fake.ran("saslStart").len();
    assert_eq!(tried, 3);
    // The next is not looked at, right password or not.
    let held = app.handle(&login_request("root", "root-pw").with_remote(here));
    assert_eq!(held.status, 429);
    assert_eq!(held.header("Retry-After"), Some("1"));
    assert!(held
        .body_text()
        .contains("Too many failed logins from this address. Try again in 1 second."));
    assert_eq!(session_id(&held), None);
    assert_eq!(fake.ran("saslStart").len(), tried, "a held login was tried");
    // Another address is not held for this one's failures.
    let other = app.handle(&login_request("root", "root-pw").with_remote(elsewhere));
    assert_eq!(other.status, 303);
    // After the wait, the right password logs in, and the count is cleared.
    std::thread::sleep(std::time::Duration::from_millis(1100));
    let later = app.handle(&login_request("root", "root-pw").with_remote(here));
    assert_eq!(later.status, 303, "{}", later.body_text());
    assert_eq!(
        app.handle(&login_request("root", "guess").with_remote(here))
            .status,
        401
    );
}

// ---------------------------------------------------------------- writes --

/// Every `hx-get` address in `html`, in order.
fn hx_gets(html: &str) -> Vec<String> {
    html.split("hx-get=\"")
        .skip(1)
        .map(|rest| rest.split('"').next().unwrap().to_string())
        .collect()
}

/// A form as the console's own page posts it: its hidden token field, and
/// the token cookie the browser holds.
fn form(url: &str, fields: &[(&str, &str)]) -> Request {
    let mut all = vec![("admin_token", TOKEN)];
    all.extend_from_slice(fields);
    Request::post(url, &all).with_header("Cookie", TOKEN_COOKIE)
}

/// A request as htmx makes it from the console's page: the token in the
/// header (`hx-headers` on the body), and the token cookie.
fn htmx(method: &str, url: &str, fields: &[(&str, &str)]) -> Request {
    let request = if method == "POST" {
        Request::post(url, fields)
    } else {
        assert!(fields.is_empty());
        Request::new(method, url)
    };
    request
        .with_header("Cookie", TOKEN_COOKIE)
        .with_header("X-Admin-Token", TOKEN)
        .with_header("HX-Request", "true")
}

fn token_of(id: impl Into<Bson>) -> String {
    secantus_admin::pagination::encode_id(&id.into()).unwrap()
}

fn stored(fake: &Fake, db: &str, coll: &str) -> Vec<Document> {
    fake.data
        .lock()
        .unwrap()
        .get(&(db.to_string(), coll.to_string()))
        .cloned()
        .unwrap_or_default()
}

/// The names of the commands that change something, of those the fake ran.
fn writes_run(fake: &Fake) -> Vec<String> {
    fake.seen
        .lock()
        .unwrap()
        .iter()
        .map(|(name, _)| name.clone())
        .filter(|name| {
            [
                "insert",
                "update",
                "delete",
                "create",
                "collMod",
                "renameCollection",
                "createIndexes",
                "dropIndexes",
                "killOp",
                "killCursors",
                "profile",
                "createUser",
                "updateUser",
                "dropUser",
                "createRole",
                "updateRole",
                "dropRole",
                "fsync",
                "validate",
                "compact",
                "drop",
                "dropDatabase",
                "secantusAdmin.pruneOplog",
                "secantusAdmin.pruneTtl",
                "secantusAdmin.backupArchive",
                "secantusAdmin.restoreArchive",
                "secantusAdmin.archiveBaseSnapshot",
            ]
            .contains(&name.as_str())
        })
        .collect()
}

/// Text as the templates escaped it, back.
fn unescape(html: &str) -> String {
    html.replace("&quot;", "\"")
        .replace("&#x2f;", "/")
        .replace("&#x27;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

/// What the editor's box holds.
fn editor_text(html: &str) -> String {
    let after = html.split("<textarea name=\"body\"").nth(1).expect("a box");
    let inside = after.split_once('>').unwrap().1;
    unescape(inside.split("</textarea>").next().unwrap())
}

/// The value of the hidden field `name`.
fn hidden(html: &str, name: &str) -> String {
    let marker = format!("<input type=\"hidden\" name=\"{name}\" value=\"");
    let after = html
        .split(&marker)
        .nth(1)
        .unwrap_or_else(|| panic!("no hidden {name}"));
    unescape(after.split('"').next().unwrap())
}

/// A document as its stored bytes.
fn bytes(doc: &Document) -> Vec<u8> {
    let mut out = Vec::new();
    doc.to_writer(&mut out).unwrap();
    out
}

/// A document with one value of each type whose width or form a careless
/// editor would change.
fn typed(id: impl Into<Bson>) -> Document {
    doc! {
        "_id": id.into(),
        "int32": 5_i32,
        "int64": 5_i64,
        "big": 9_007_199_254_740_993_i64,
        "double": 5.0_f64,
        "fraction": 0.1_f64,
        "decimal": "12.3400".parse::<bson::Decimal128>().unwrap(),
        "date": bson::DateTime::from_millis(1_700_000_000_123),
        "old_date": bson::DateTime::from_millis(-1),
        "binary": bson::Binary {
            subtype: bson::spec::BinarySubtype::Generic,
            bytes: vec![0, 1, 254, 255],
        },
        "uuid": bson::Binary {
            subtype: bson::spec::BinarySubtype::Uuid,
            bytes: (0..16).collect(),
        },
        "oid": bson::oid::ObjectId::parse_str("5f1d7f3e9c1e4b0001a1b2c3").unwrap(),
        "nested": {"z": 1_i64, "a": [1_i32, 2_i64, 3.0_f64, {"deep": 4_i64}]},
        "regex": bson::Regex { pattern: "^a".to_string(), options: "i".to_string() },
        "timestamp": bson::Timestamp { time: 7, increment: 9 },
        "null": Bson::Null,
        "text": "<b>\"quoted\" & 'single'</b>",
    }
}

#[test]
fn the_write_controls_are_on_their_pages_and_each_carries_the_token() {
    let fake = Fake::with(&[("shop", "orders", numbered(2)), ("shop", "capped", vec![])]);
    let app = app(&fake);

    // htmx sends the token as a header on every request it makes.
    for url in ["/", "/db", "/db/shop", "/db/shop/orders", "/insert"] {
        let html = app.handle(&authed(url)).body_text();
        assert!(
            html.contains("<body hx-headers='{\"X-Admin-Token\": \"test-token\"}'>"),
            "{url}"
        );
        assert!(
            html.contains("<a href=\"/insert\" class=\""),
            "{url} does not link Insert"
        );
    }

    // The collections page: a create form, and a modify and a rename form
    // for each collection; every one a plain form with the hidden field.
    let html = app.handle(&authed("/db/shop")).body_text();
    assert!(html.contains("action=\"/db/shop/collections\""));
    for coll in ["orders", "capped"] {
        assert!(html.contains(&format!("action=\"/db/shop/{coll}/collmod\"")));
        assert!(html.contains(&format!("action=\"/db/shop/{coll}/rename\"")));
    }
    assert_eq!(html.matches("<form").count(), 5);
    assert_eq!(html.matches("method=\"post\"").count(), 5);
    assert_eq!(
        html.matches("<input type=\"hidden\" name=\"admin_token\" value=\"test-token\" />")
            .count(),
        5
    );

    // The collection page: View, Edit and Delete for each row, each a GET
    // that opens a modal.
    let html = app.handle(&authed("/db/shop/orders")).body_text();
    let one = token_of(1);
    assert_eq!(
        hx_gets(&html)[..3],
        [
            format!("/db/shop/orders/docs/{one}"),
            format!("/db/shop/orders/docs/{one}/edit"),
            format!("/db/shop/orders/docs/{one}/delete-confirm"),
        ]
    );
    assert_eq!(hx_gets(&html).len(), 6);
    assert!(!html.contains("hx-post") && !html.contains("hx-delete"));

    // The insert page.
    let page = app.handle(&authed("/insert"));
    assert_eq!(page.status, 200);
    let html = page.body_text();
    assert_chrome(&html);
    assert!(html.contains("<h1>Insert</h1>"));
    assert!(html.contains("class=\"nav-current\">Insert</a>"));
    assert!(html.contains("<form class=\"filter-form\" method=\"post\" action=\"/insert\""));
    assert!(html.contains("<input type=\"hidden\" name=\"admin_token\" value=\"test-token\" />"));
    assert!(html.contains("<option value=\"shop\"></option>"));
    // Opening pages wrote nothing.
    assert_eq!(writes_run(&fake), Vec::<String>::new());
}

#[test]
fn a_collection_is_created_with_its_options_and_the_page_says_so() {
    let fake = Fake::with(&[("shop", "orders", numbered(1))]);
    let app = app(&fake);
    let created = app.handle(&form(
        "/db/shop/collections",
        &[
            ("name", "events"),
            (
                "options",
                r#"{"capped": true, "size": {"$numberLong": "4096"}}"#,
            ),
        ],
    ));
    assert_eq!(created.status, 303, "{}", created.body_text());
    let location = created.header("Location").unwrap().to_string();
    assert_eq!(location, "/db/shop?notice=Created%20shop.events");
    assert_eq!(
        fake.ran("create"),
        [doc! {"create": "events", "capped": true, "size": 4096_i64}]
    );
    assert_eq!(stored(&fake, "shop", "events"), Vec::<Document>::new());

    let page = app.handle(&authed(&location));
    assert_eq!(page.status, 200);
    let html = page.body_text();
    assert!(html.contains("<div class=\"notice\">Created shop.events</div>"));
    assert!(html.contains("<a href=\"/db/shop/events\">events</a>"));

    // No options is no options.
    let plain = app.handle(&form(
        "/db/shop/collections",
        &[("name", "plain"), ("options", "  ")],
    ));
    assert_eq!(plain.status, 303);
    assert_eq!(fake.ran("create")[1], doc! {"create": "plain"});
}

#[test]
fn a_name_goes_to_the_server_as_it_was_typed() {
    let fake = Fake::with(&[("shop", "orders", numbered(1))]);
    let app = app(&fake);
    // Not trimmed, not checked: the server is the judge of a namespace.
    for name in [" padded ", "with.dot", "$dollar", "sys\ttab", "a/b?c#d%20"] {
        let created = app.handle(&form("/db/shop/collections", &[("name", name)]));
        assert_eq!(created.status, 303, "{name:?}: {}", created.body_text());
        assert_eq!(
            fake.ran("create").last().unwrap().get_str("create"),
            Ok(name),
            "{name:?}"
        );
    }
    let renamed = app.handle(&form("/db/shop/orders/rename", &[("target", " to ")]));
    assert_eq!(renamed.status, 303);
    assert_eq!(
        fake.ran("renameCollection")[0].get_str("to"),
        Ok("shop. to ")
    );
    let inserted = app.handle(&form(
        "/insert",
        &[("db", " d "), ("coll", " c "), ("docs", "{\"_id\": 1}")],
    ));
    assert_eq!(inserted.status, 200, "{}", inserted.body_text());
    assert_eq!(stored(&fake, " d ", " c "), [doc! {"_id": 1}]);

    // And the judge's refusal, here of the empty name, is what the page says.
    let empty = app.handle(&form("/db/shop/collections", &[("name", "")]));
    assert_eq!(empty.status, 400);
    assert!(empty
        .body_text()
        .contains("<div class=\"error\">Invalid namespace specified &#x27;shop.&#x27;</div>"));
}

#[test]
fn a_create_the_server_refuses_is_said_on_the_page_and_nothing_is_reported_done() {
    let fake = Fake::with(&[("shop", "orders", numbered(1))]);
    let app = app(&fake);
    for (fields, says) in [
        (
            vec![("name", "orders")],
            "<div class=\"error\">Collection shop.orders already exists.</div>",
        ),
        (
            vec![("name", "x"), ("options", "{nope")],
            "<div class=\"error\">Options is not valid Extended JSON: ",
        ),
        (
            vec![("name", "x"), ("options", "[1]")],
            "<div class=\"error\">Options must be a JSON object.</div>",
        ),
        (
            vec![("name", "x"), ("options", r#"{"create": "y"}"#)],
            "<div class=\"error\">The options must not have a field named create",
        ),
    ] {
        let response = app.handle(&form("/db/shop/collections", &fields));
        assert_eq!(response.status, 400, "{fields:?}");
        assert_eq!(response.header("Location"), None);
        let html = response.body_text();
        assert_chrome(&html);
        assert!(html.contains(says), "{fields:?}: {html}");
        assert!(!html.contains("class=\"notice\""), "{fields:?}");
        // The list is still there to read.
        assert!(html.contains("<a href=\"/db/shop/orders\">orders</a>"));
    }
    // Only the first reached the server; nothing was created by any.
    assert_eq!(fake.ran("create").len(), 1);
    assert_eq!(stored(&fake, "shop", "x"), Vec::<Document>::new());
    assert!(!fake
        .data
        .lock()
        .unwrap()
        .contains_key(&("shop".to_string(), "x".to_string())));
}

#[test]
fn a_collection_is_modified_with_the_changes_as_typed() {
    let fake = Fake::with(&[("shop", "orders", numbered(1))]);
    let app = app(&fake);
    let modified = app.handle(&form(
        "/db/shop/orders/collmod",
        &[(
            "changes",
            r#"{"validator": {"qty": {"$gt": -1}}, "validationAction": "warn"}"#,
        )],
    ));
    assert_eq!(modified.status, 303, "{}", modified.body_text());
    assert_eq!(
        modified.header("Location"),
        Some("/db/shop?notice=Modified%20shop.orders")
    );
    assert_eq!(
        fake.ran("collMod"),
        [doc! {
            "collMod": "orders",
            "validator": {"qty": {"$gt": -1}},
            "validationAction": "warn",
        }]
    );

    for (changes, says) in [
        (
            "",
            "Changes document is required — collMod with no changes is a no-op.",
        ),
        (
            "{}",
            "Changes document is required — collMod with no changes is a no-op.",
        ),
        ("nope", "Changes is not valid Extended JSON: "),
        ("7", "Changes must be a JSON object."),
    ] {
        let response = app.handle(&form("/db/shop/orders/collmod", &[("changes", changes)]));
        assert_eq!(response.status, 400, "{changes:?}");
        assert!(response.body_text().contains(says), "{changes:?}");
    }
    assert_eq!(fake.ran("collMod").len(), 1);

    // The server's own refusal.
    let missing = app.handle(&form(
        "/db/shop/nowhere/collmod",
        &[("changes", r#"{"validationLevel": "off"}"#)],
    ));
    assert_eq!(missing.status, 400);
    assert!(missing
        .body_text()
        .contains("<div class=\"error\">ns does not exist: shop.nowhere</div>"));
}

#[test]
fn a_collection_is_renamed_within_its_database_or_to_another() {
    let fake = Fake::with(&[
        ("shop", "orders", numbered(2)),
        ("shop", "taken", numbered(1)),
    ]);
    let app = app(&fake);

    let renamed = app.handle(&form("/db/shop/orders/rename", &[("target", "sales")]));
    assert_eq!(renamed.status, 303, "{}", renamed.body_text());
    assert_eq!(
        renamed.header("Location"),
        Some("/db/shop?notice=Renamed%20shop.orders%20to%20shop.sales")
    );
    assert_eq!(
        fake.ran("renameCollection")[0],
        doc! {"renameCollection": "shop.orders", "to": "shop.sales", "dropTarget": false}
    );
    assert_eq!(stored(&fake, "shop", "sales"), numbered(2));

    // A target with a dot is a whole namespace.
    let moved = app.handle(&form(
        "/db/shop/sales/rename",
        &[("target", "archive.sales_2024")],
    ));
    assert_eq!(moved.status, 303);
    assert_eq!(
        fake.ran("renameCollection")[1].get_str("to"),
        Ok("archive.sales_2024")
    );
    assert_eq!(stored(&fake, "archive", "sales_2024"), numbered(2));

    // Onto a collection that exists: refused, unless the box is ticked.
    let onto = app.handle(&form(
        "/db/archive/sales_2024/rename",
        &[("target", "shop.taken")],
    ));
    assert_eq!(onto.status, 400);
    let html = onto.body_text();
    assert!(html.contains("<div class=\"error\">target namespace exists</div>"));
    assert!(html.contains("<h1>Collections in archive</h1>"));
    assert_eq!(stored(&fake, "shop", "taken"), numbered(1));

    let dropped = app.handle(&form(
        "/db/archive/sales_2024/rename",
        &[("target", "shop.taken"), ("drop_target", "1")],
    ));
    assert_eq!(dropped.status, 303);
    assert_eq!(
        fake.ran("renameCollection")[3].get_bool("dropTarget"),
        Ok(true)
    );
    assert_eq!(stored(&fake, "shop", "taken"), numbered(2));

    // No source.
    let missing = app.handle(&form("/db/shop/ghost/rename", &[("target", "x")]));
    assert_eq!(missing.status, 400);
    assert!(missing
        .body_text()
        .contains("Source collection shop.ghost does not exist"));
}

#[test]
fn the_insert_page_inserts_one_document_an_array_or_a_line_each() {
    let fake = Fake::with(&[("shop", "orders", vec![])]);
    let app = app(&fake);

    let one = app.handle(&form(
        "/insert",
        &[
            ("db", "shop"),
            ("coll", "orders"),
            (
                "docs",
                r#"{"_id": 1, "qty": 2, "price": {"$numberDecimal": "9.99"}, "big": 5000000000}"#,
            ),
        ],
    ));
    assert_eq!(one.status, 200, "{}", one.body_text());
    let html = one.body_text();
    assert_chrome(&html);
    assert!(
        html.contains("— 1 doc into <code>shop.orders</code>"),
        "{html}"
    );
    assert!(html.contains("&quot;insertedCount&quot;: 1"));
    // The names stay for the next insert; the documents do not.
    assert!(html.contains("insertPage({\"coll\":\"orders\",\"db\":\"shop\",\"docs\":\"\"})"));
    assert_eq!(
        stored(&fake, "shop", "orders"),
        [doc! {
            "_id": 1_i32,
            "qty": 2_i32,
            "price": "9.99".parse::<bson::Decimal128>().unwrap(),
            "big": 5_000_000_000_i64,
        }]
    );

    let array = app.handle(&form(
        "/insert",
        &[
            ("db", "shop"),
            ("coll", "orders"),
            ("docs", r#"[{"_id": 2}, {"_id": 3, "a": [1, 2]}]"#),
        ],
    ));
    assert_eq!(array.status, 200);
    assert!(array
        .body_text()
        .contains("— 2 docs into <code>shop.orders</code>"));

    let lines = app.handle(&form(
        "/insert",
        &[
            ("db", "shop"),
            ("coll", "fresh"),
            (
                "docs",
                "{\"_id\": \"a\"}\n\n{\"_id\": \"b\"}\r\n{\"_id\": \"c\"}\n",
            ),
        ],
    ));
    assert_eq!(lines.status, 200);
    assert_eq!(stored(&fake, "shop", "orders").len(), 3);
    // Into a collection that was not there: the server makes it.
    assert_eq!(
        stored(&fake, "shop", "fresh"),
        [doc! {"_id": "a"}, doc! {"_id": "b"}, doc! {"_id": "c"}]
    );
    // One command an insert, in order.
    let commands = fake.ran("insert");
    assert_eq!(commands.len(), 3);
    assert!(commands.iter().all(|c| c.get_bool("ordered") == Ok(true)));
}

#[test]
fn a_document_inserted_without_an_id_gets_an_objectid_and_the_page_shows_it() {
    let fake = Fake::with(&[]);
    let app = app(&fake);
    let response = app.handle(&form(
        "/insert",
        &[
            ("db", "shop"),
            ("coll", "orders"),
            ("docs", r#"[{"a": 1}, {"a": 2}]"#),
        ],
    ));
    assert_eq!(response.status, 200, "{}", response.body_text());
    let docs = stored(&fake, "shop", "orders");
    assert_eq!(docs.len(), 2);
    let html = response.body_text();
    for doc in &docs {
        // First, as a driver puts it.
        assert_eq!(doc.keys().next().map(String::as_str), Some("_id"));
        let id = doc.get_object_id("_id").unwrap();
        assert!(
            html.contains(&format!("&quot;$oid&quot;: &quot;{}&quot;", id.to_hex())),
            "{html}"
        );
    }
    assert_ne!(docs[0].get("_id"), docs[1].get("_id"));
}

#[test]
fn what_the_insert_page_cannot_insert_is_said_and_nothing_is_sent() {
    let fake = Fake::with(&[]);
    let app = app(&fake);
    for (fields, says) in [
        (
            [("db", ""), ("coll", "c"), ("docs", "{}")],
            vec!["Database is required."],
        ),
        (
            [("db", "d"), ("coll", ""), ("docs", "{}")],
            vec!["Collection is required."],
        ),
        (
            [("db", ""), ("coll", ""), ("docs", "")],
            vec![
                "Database is required.",
                "Collection is required.",
                "Document(s) field is required.",
            ],
        ),
        (
            [("db", "d"), ("coll", "c"), ("docs", "[]")],
            vec!["Document array is empty."],
        ),
        (
            [("db", "d"), ("coll", "c"), ("docs", "[{}, 5]")],
            vec!["Element 1 is not a JSON object."],
        ),
        (
            [("db", "d"), ("coll", "c"), ("docs", "5")],
            vec!["Documents must be a JSON object or array of objects."],
        ),
        (
            [("db", "d"), ("coll", "c"), ("docs", "{\"a\": 1}\n{oops")],
            vec!["Line 2 is not valid Extended JSON: "],
        ),
        (
            [("db", "d"), ("coll", "c"), ("docs", "{\"a\": 1}\n[2]")],
            vec!["Line 2 is not a JSON object."],
        ),
    ] {
        let response = app.handle(&form("/insert", &fields));
        assert_eq!(response.status, 400, "{fields:?}");
        let html = response.body_text();
        assert_chrome(&html);
        for message in says {
            assert!(
                html.contains(&format!("<div class=\"error\">{message}")),
                "{fields:?}: {message}"
            );
        }
        assert!(!html.contains("Inserted"), "{fields:?}");
    }
    assert_eq!(writes_run(&fake), Vec::<String>::new());

    // What was typed is still in the form, to correct.
    let kept = app
        .handle(&form(
            "/insert",
            &[("db", "d"), ("coll", "c"), ("docs", "{\"a\": <1>}")],
        ))
        .body_text();
    assert!(
        kept.contains("{&quot;a&quot;: &lt;1&gt;}</textarea>"),
        "{kept}"
    );
}

#[test]
fn a_duplicate_key_on_insert_is_an_error_not_a_success() {
    let fake = Fake::with(&[("shop", "orders", numbered(1))]);
    let app = app(&fake);
    // The command answers ok: 1 with the failure in writeErrors.
    let one = app.handle(&form(
        "/insert",
        &[("db", "shop"), ("coll", "orders"), ("docs", "{\"_id\": 1}")],
    ));
    assert_eq!(one.status, 400);
    let html = one.body_text();
    assert!(
        html.contains(
            "<div class=\"error\">E11000 duplicate key error collection: shop.orders index: \
             _id_ dup key: { _id: 1 }</div>"
        ),
        "{html}"
    );
    assert!(!html.contains("Inserted"));
    assert!(!html.contains("were inserted before"));
    assert_eq!(stored(&fake, "shop", "orders"), numbered(1));

    // Part-way through several: said, with how far it got.
    let several = app.handle(&form(
        "/insert",
        &[
            ("db", "shop"),
            ("coll", "orders"),
            ("docs", "[{\"_id\": 7}, {\"_id\": 1}, {\"_id\": 8}]"),
        ],
    ));
    assert_eq!(several.status, 400);
    let html = several.body_text();
    assert!(html.contains("E11000 duplicate key error"));
    assert!(html.contains(
        "<div class=\"error\">1 of the 3 documents were inserted before this error; the rest \
         were not.</div>"
    ));
    assert!(!html.contains("Inserted"));
    let ids: Vec<i32> = stored(&fake, "shop", "orders")
        .iter()
        .map(|d| d.get_i32("_id").unwrap())
        .collect();
    assert_eq!(ids, [1, 7]);

    // A command refused outright.
    fake.fault("insert", Fault::Refuse("Document failed validation"));
    let refused = app.handle(&form(
        "/insert",
        &[("db", "shop"), ("coll", "orders"), ("docs", "{\"_id\": 9}")],
    ));
    assert_eq!(refused.status, 400);
    assert!(refused
        .body_text()
        .contains("<div class=\"error\">Document failed validation</div>"));
}

#[test]
fn the_insert_pages_collection_suggestions_are_json() {
    let fake = Fake::with(&[
        ("shop", "orders", vec![]),
        ("shop", "capped", vec![]),
        ("hr", "people", vec![]),
    ]);
    let app = app(&fake);
    for (url, names) in [
        ("/insert/_collections?db=shop", vec!["capped", "orders"]),
        ("/insert/_collections?db=nowhere", vec![]),
        ("/insert/_collections?db=", vec![]),
        ("/insert/_collections", vec![]),
    ] {
        let response = app.handle(&authed(url));
        assert_eq!(response.status, 200, "{url}");
        assert_eq!(response.content_type, "application/json");
        let body: serde_json::Value = serde_json::from_slice(&response.body).unwrap();
        assert_eq!(body, serde_json::json!({"collections": names}), "{url}");
    }
    // A server that will not list them: no suggestions, not an error.
    fake.fault("listCollections", Fault::Refuse("not today"));
    let response = app.handle(&authed("/insert/_collections?db=shop"));
    assert_eq!(response.status, 200);
    assert_eq!(response.body_text(), r#"{"collections":[]}"#);
}

#[test]
fn the_editor_shows_canonical_extended_json_and_saving_it_untouched_changes_nothing() {
    let original = typed(1);
    let fake = Fake::with(&[("shop", "orders", vec![original.clone(), typed(2)])]);
    let app = app(&fake);
    let url = format!("/db/shop/orders/docs/{}", token_of(1));

    let modal = app.handle(&htmx("GET", &format!("{url}/edit"), &[]));
    assert_eq!(modal.status, 200, "{}", modal.body_text());
    let html = modal.body_text();
    assert!(html.contains("<h2 id=\"modal-title\">Edit document</h2>"));
    assert!(!html.contains("<aside class=\"sidebar\">"));
    assert!(html.contains(&format!("hx-post=\"{url}\"")));
    assert!(html.contains(&format!("hx-target=\"#row-{}\"", token_of(1))));
    let text = editor_text(&html);
    // Every number says which number it is.
    for typed_value in [
        r#""int32": {
    "$numberInt": "5"
  }"#,
        r#""int64": {
    "$numberLong": "5"
  }"#,
        r#""double": {
    "$numberDouble": "5.0"
  }"#,
        r#""$numberDecimal": "12.3400""#,
        r#""$numberLong": "1700000000123""#,
        r#""$oid": "5f1d7f3e9c1e4b0001a1b2c3""#,
        r#""base64": "AAH+/w==""#,
    ] {
        assert!(text.contains(typed_value), "{typed_value} not in {text}");
    }
    let loaded = hidden(&html, "loaded");
    assert_eq!(loaded.len(), 64);

    // Saved as it was shown.
    let saved = app.handle(&htmx("POST", &url, &[("body", &text), ("loaded", &loaded)]));
    assert_eq!(saved.status, 200, "{}", saved.body_text());
    assert_eq!(saved.header("HX-Trigger"), Some("doc-saved"));
    assert_eq!(saved.header("HX-Retarget"), None);
    let row = saved.body_text();
    assert!(
        row.starts_with(&format!("<tr id=\"row-{}\">", token_of(1))),
        "{row}"
    );
    assert!(row.contains("/edit\"") && row.contains("/delete-confirm\""));

    let now = stored(&fake, "shop", "orders");
    assert_eq!(bytes(&now[0]), bytes(&original), "the document changed");
    assert_eq!(bytes(&now[1]), bytes(&typed(2)), "another document changed");

    // What was sent: one update, by _id and only if the document is still
    // the one that was read, a replacement, never an upsert.
    let updates = fake.ran("update");
    assert_eq!(updates.len(), 1);
    let update = updates[0].get_array("updates").unwrap()[0]
        .as_document()
        .unwrap();
    assert_eq!(update.get_bool("upsert"), Ok(false));
    assert_eq!(update.get_bool("multi"), Ok(false));
    let q = update.get_document("q").unwrap();
    assert_eq!(q.get("_id"), Some(&Bson::Int32(1)));
    let compared = q.get_document("$expr").unwrap().get_array("$eq").unwrap();
    assert_eq!(compared[0], Bson::String("$$ROOT".to_string()));
    assert_eq!(
        bytes(
            compared[1]
                .as_document()
                .unwrap()
                .get_document("$literal")
                .unwrap()
        ),
        bytes(&original)
    );
    assert_eq!(bytes(update.get_document("u").unwrap()), bytes(&original));
}

#[test]
fn an_edit_changes_what_was_changed_and_keeps_every_other_type() {
    let original = typed(1);
    let fake = Fake::with(&[("shop", "orders", vec![original.clone()])]);
    let app = app(&fake);
    let url = format!("/db/shop/orders/docs/{}", token_of(1));
    let html = app
        .handle(&htmx("GET", &format!("{url}/edit"), &[]))
        .body_text();
    let (text, loaded) = (editor_text(&html), hidden(&html, "loaded"));

    // One value replaced, in the relaxed form a person types, and a field
    // added at the end.
    let was = "\"fraction\": {\n    \"$numberDouble\": \"0.1\"\n  }";
    assert!(text.contains(was), "{text}");
    let edited = text.replace(was, "\"fraction\": 0.25");
    let edited = format!(
        "{},\n  \"added\": 7\n}}",
        edited.trim_end().strip_suffix('}').unwrap().trim_end()
    );
    let saved = app.handle(&htmx(
        "POST",
        &url,
        &[("body", &edited), ("loaded", &loaded)],
    ));
    assert_eq!(saved.status, 200, "{}", saved.body_text());
    // The row shows the new document.
    assert!(saved.body_text().contains("&quot;added&quot;: 7"));

    let mut expected = original.clone();
    expected.insert("fraction", 0.25_f64);
    expected.insert("added", 7_i32);
    let now = stored(&fake, "shop", "orders");
    assert_eq!(now.len(), 1);
    assert_eq!(bytes(&now[0]), bytes(&expected));

    // The editor opened on the old document can no longer save: it would
    // undo the change.
    let stale = app.handle(&htmx("POST", &url, &[("body", &text), ("loaded", &loaded)]));
    assert_eq!(stale.status, 409);
    assert!(stale.body_text().contains("was changed by someone else"));
    assert_eq!(bytes(&stored(&fake, "shop", "orders")[0]), bytes(&expected));
    assert_eq!(fake.ran("update").len(), 1);
}

#[test]
fn an_edit_may_leave_the_id_out_and_may_not_change_it() {
    // An int64 _id: the address's token says 5, the document says which 5.
    let fake = Fake::with(&[(
        "shop",
        "orders",
        vec![doc! {"_id": 5_i64, "a": 1}, doc! {"_id": 6_i64, "a": 1}],
    )]);
    let app = app(&fake);
    let url = format!("/db/shop/orders/docs/{}", token_of(5_i64));
    let html = app
        .handle(&htmx("GET", &format!("{url}/edit"), &[]))
        .body_text();
    let loaded = hidden(&html, "loaded");
    assert!(editor_text(&html).contains("\"$numberLong\": \"5\""));

    for (body, status, says) in [
        // Another document's _id, the same number as another type, a string.
        (
            r#"{"_id": {"$numberLong": "6"}, "a": 2}"#,
            400,
            "_id is immutable.",
        ),
        (r#"{"_id": 5, "a": 2}"#, 400, "_id is immutable."),
        (
            r#"{"_id": {"$numberDouble": "5.0"}, "a": 2}"#,
            400,
            "_id is immutable.",
        ),
        (r#"{"_id": "5", "a": 2}"#, 400, "_id is immutable."),
        (r#"{"a": "#, 400, "Document is not valid Extended JSON: "),
        (r#"[{"a": 2}]"#, 400, "Document must be a JSON object."),
        (
            r#"{"$set": {"a": 2}}"#,
            400,
            "A top-level field name cannot start with $ ($set)",
        ),
    ] {
        let refused = app.handle(&htmx("POST", &url, &[("body", body), ("loaded", &loaded)]));
        assert_eq!(refused.status, status, "{body}");
        // The editor again, in the modal, with what was typed and why not.
        assert_eq!(refused.header("HX-Retarget"), Some("#modal"), "{body}");
        assert_eq!(refused.header("HX-Reswap"), Some("innerHTML"), "{body}");
        assert_eq!(refused.header("HX-Trigger"), None, "{body}");
        let html = refused.body_text();
        assert!(
            html.contains(&format!("<div class=\"error\">{says}")),
            "{body}: {html}"
        );
        assert_eq!(editor_text(&html), body);
        assert_eq!(hidden(&html, "loaded"), loaded);
    }
    assert_eq!(writes_run(&fake), Vec::<String>::new());

    // Left out, it is the document's own, first.
    let saved = app.handle(&htmx(
        "POST",
        &url,
        &[("body", r#"{"a": 2}"#), ("loaded", &loaded)],
    ));
    assert_eq!(saved.status, 200, "{}", saved.body_text());
    let now = stored(&fake, "shop", "orders");
    assert_eq!(bytes(&now[0]), bytes(&doc! {"_id": 5_i64, "a": 2}));
    assert_eq!(bytes(&now[1]), bytes(&doc! {"_id": 6_i64, "a": 1}));
}

#[test]
fn a_document_that_vanished_or_changed_since_the_editor_opened_is_reported_not_overwritten() {
    let fake = Fake::with(&[("shop", "orders", numbered(3))]);
    let app = app(&fake);
    let open = |id: i32| {
        let url = format!("/db/shop/orders/docs/{}", token_of(id));
        let html = app
            .handle(&htmx("GET", &format!("{url}/edit"), &[]))
            .body_text();
        (url, editor_text(&html), hidden(&html, "loaded"))
    };
    let replace_stored = |id: i32, with: Option<Document>| {
        let mut data = fake.data.lock().unwrap();
        let docs = data
            .get_mut(&("shop".to_string(), "orders".to_string()))
            .unwrap();
        let at = docs
            .iter()
            .position(|d| d.get_i32("_id") == Ok(id))
            .unwrap();
        match with {
            Some(doc) => docs[at] = doc,
            None => {
                docs.remove(at);
            }
        }
    };

    // Deleted by someone else while the editor was open.
    let (url, text, loaded) = open(1);
    replace_stored(1, None);
    let gone = app.handle(&htmx("POST", &url, &[("body", &text), ("loaded", &loaded)]));
    assert_eq!(gone.status, 409);
    assert_eq!(gone.header("HX-Retarget"), Some("#modal"));
    assert!(gone
        .body_text()
        .contains("<div class=\"error\">Document no longer exists.</div>"));
    // Not created again: a save is never an upsert.
    assert_eq!(stored(&fake, "shop", "orders").len(), 2);
    assert_eq!(writes_run(&fake), Vec::<String>::new());

    // Changed by someone else while the editor was open.
    let (url, text, loaded) = open(2);
    let theirs = doc! {"_id": 2, "label": "theirs"};
    replace_stored(2, Some(theirs.clone()));
    let mine = text.replace("row-2", "mine");
    let changed = app.handle(&htmx("POST", &url, &[("body", &mine), ("loaded", &loaded)]));
    assert_eq!(changed.status, 409);
    let html = changed.body_text();
    assert!(html.contains("was changed by someone else"), "{html}");
    assert!(html.contains("Nothing was saved"));
    // What was typed is not lost with the refusal.
    assert_eq!(editor_text(&html), mine);
    assert_eq!(stored(&fake, "shop", "orders")[0], theirs);
    assert_eq!(writes_run(&fake), Vec::<String>::new());

    // Changed only in a type: 5 as an int32 became 5 as an int64. Still a
    // change.
    replace_stored(3, Some(doc! {"_id": 3, "n": 5_i32}));
    let (url, text, loaded) = open(3);
    replace_stored(3, Some(doc! {"_id": 3, "n": 5_i64}));
    let retyped = app.handle(&htmx("POST", &url, &[("body", &text), ("loaded", &loaded)]));
    assert_eq!(retyped.status, 409);
    assert_eq!(
        bytes(&stored(&fake, "shop", "orders")[1]),
        bytes(&doc! {"_id": 3, "n": 5_i64})
    );

    // Changed between the console's own read and its write: the update
    // itself compares, so it replaces nothing.
    let (url, text, loaded) = open(3);
    let late = doc! {"_id": 3, "n": 6_i64, "by": "another client"};
    *fake.meanwhile.lock().unwrap() = Some(late.clone());
    let raced = app.handle(&htmx(
        "POST",
        &url,
        &[
            ("body", &text.replace("\"5\"", "\"50\"")),
            ("loaded", &loaded),
        ],
    ));
    assert_eq!(raced.status, 409, "{}", raced.body_text());
    assert!(raced.body_text().contains("was changed by someone else"));
    assert_eq!(
        fake.ran("update").len(),
        1,
        "the update was sent, and matched nothing"
    );
    assert_eq!(stored(&fake, "shop", "orders")[1], late);

    // A form with no fingerprint at all, as a script might send.
    let bare = app.handle(&htmx("POST", &url, &[("body", "{\"n\": 1}")]));
    assert_eq!(bare.status, 409);
    assert_eq!(stored(&fake, "shop", "orders")[1], late);
}

#[test]
fn a_document_extended_json_cannot_write_is_shown_but_cannot_be_saved() {
    // A sub-document that is itself shaped like a type wrapper: as text it
    // is the number, and saving it would store the number.
    let odd = doc! {"_id": 1, "a": {"$numberLong": "1"}};
    let fake = Fake::with(&[("shop", "orders", vec![odd.clone()])]);
    let app = app(&fake);
    let url = format!("/db/shop/orders/docs/{}", token_of(1));
    let modal = app.handle(&htmx("GET", &format!("{url}/edit"), &[]));
    assert_eq!(modal.status, 200);
    let html = modal.body_text();
    assert!(
        html.contains("This document cannot be edited here"),
        "{html}"
    );
    assert!(!html.contains("hx-post"));
    assert!(!html.contains(">Save</button>"));
    assert!(html.contains(" readonly>"));
    // And a save sent anyway carries no fingerprint that matches.
    let forced = app.handle(&htmx(
        "POST",
        &url,
        &[
            ("body", &editor_text(&html)),
            ("loaded", &hidden(&html, "loaded")),
        ],
    ));
    assert_eq!(forced.status, 409);
    assert_eq!(stored(&fake, "shop", "orders"), [odd]);
    assert_eq!(writes_run(&fake), Vec::<String>::new());
}

#[test]
fn a_save_the_server_refuses_is_said_in_the_modal() {
    let fake = Fake::with(&[("shop", "orders", numbered(1))]);
    let app = app(&fake);
    let url = format!("/db/shop/orders/docs/{}", token_of(1));
    let html = app
        .handle(&htmx("GET", &format!("{url}/edit"), &[]))
        .body_text();
    let (text, loaded) = (editor_text(&html), hidden(&html, "loaded"));
    fake.fault("update", Fault::Refuse("Document failed validation"));
    let refused = app.handle(&htmx("POST", &url, &[("body", &text), ("loaded", &loaded)]));
    assert_eq!(refused.status, 400);
    assert_eq!(refused.header("HX-Retarget"), Some("#modal"));
    assert_eq!(refused.header("HX-Trigger"), None);
    assert!(refused
        .body_text()
        .contains("<div class=\"error\">Document failed validation</div>"));
    assert_eq!(stored(&fake, "shop", "orders"), numbered(1));

    // No reply at all is the console's failure, not the operator's.
    fake.fault("update", Fault::Unreachable("the engine is closed"));
    let failed = app.handle(&htmx("POST", &url, &[("body", &text), ("loaded", &loaded)]));
    assert_eq!(failed.status, 500);
    assert_eq!(failed.header("HX-Retarget"), Some("#modal"));
    assert_eq!(failed.header("HX-Trigger"), None);
    assert!(failed
        .body_text()
        .contains("<h2 id=\"modal-title\">Not done</h2>"));
}

#[test]
fn a_delete_is_confirmed_in_a_modal_and_then_deletes_one_document() {
    let fake = Fake::with(&[("shop", "orders", numbered(3))]);
    let app = app(&fake);
    let url = format!("/db/shop/orders/docs/{}", token_of(2));

    let modal = app.handle(&htmx("GET", &format!("{url}/delete-confirm"), &[]));
    assert_eq!(modal.status, 200);
    let html = modal.body_text();
    assert!(html.contains("<h2 id=\"modal-title\">Delete document</h2>"));
    assert!(html.contains("This cannot be undone."));
    assert!(html.contains("&quot;label&quot;: &quot;row-2&quot;"));
    // The button works once the _id has been typed.
    assert!(html.contains("data-confirm=\"2\""));
    assert!(html.contains("x-bind:disabled=\"confirm !== $root.dataset.confirm\""));
    assert!(html.contains(&format!("hx-delete=\"{url}\"")));
    // Opening the modal deleted nothing.
    assert_eq!(stored(&fake, "shop", "orders").len(), 3);
    assert_eq!(writes_run(&fake), Vec::<String>::new());

    let deleted = app.handle(&htmx("DELETE", &url, &[]));
    assert_eq!(deleted.status, 200);
    assert_eq!(deleted.body_text(), "", "the row is replaced by nothing");
    assert_eq!(deleted.header("HX-Trigger"), Some("doc-deleted"));
    let ids: Vec<i32> = stored(&fake, "shop", "orders")
        .iter()
        .map(|d| d.get_i32("_id").unwrap())
        .collect();
    assert_eq!(ids, [1, 3]);
    assert_eq!(
        fake.ran("delete"),
        [doc! {"delete": "orders", "deletes": [{"q": {"_id": 2}, "limit": 1}], "ordered": true}]
    );

    // Already gone: gone.
    let again = app.handle(&htmx("DELETE", &url, &[]));
    assert_eq!(again.status, 200);
    assert_eq!(stored(&fake, "shop", "orders").len(), 2);

    // Refused by the server: said, in a modal, and not reported done.
    fake.fault("delete", Fault::Refuse("not on this collection"));
    let refused = app.handle(&htmx(
        "DELETE",
        &format!("/db/shop/orders/docs/{}", token_of(1)),
        &[],
    ));
    assert_eq!(refused.status, 400);
    assert_eq!(refused.header("HX-Trigger"), None);
    assert_eq!(refused.header("HX-Retarget"), Some("#modal"));
    assert!(refused
        .body_text()
        .contains("<div class=\"error\">not on this collection</div>"));
    assert_eq!(stored(&fake, "shop", "orders").len(), 2);
}

#[test]
fn an_id_with_a_quote_in_it_is_data_in_the_delete_modal_never_script() {
    let hostile = "x' || alert(1) || '";
    let fake = Fake::with(&[("shop", "orders", vec![doc! {"_id": hostile, "a": 1}])]);
    let app = app(&fake);
    let url = format!("/db/shop/orders/docs/{}/delete-confirm", token_of(hostile));
    let html = app.handle(&htmx("GET", &url, &[])).body_text();
    assert!(
        html.contains("data-confirm=\"x&#x27; || alert(1) || &#x27;\""),
        "{html}"
    );
    // No Alpine expression has the _id in it.
    for line in html.lines().filter(|l| {
        let l = l.trim_start();
        l.starts_with("x-") || l.starts_with('@') || l.starts_with("hx-on")
    }) {
        assert!(!line.contains("alert"), "{line}");
    }
}

#[test]
fn a_modal_for_a_document_that_is_not_there_is_an_error_modal() {
    let fake = Fake::with(&[("shop", "orders", numbered(1))]);
    let app = app(&fake);
    let missing = format!("/db/shop/orders/docs/{}", token_of(99));
    for (url, status, says) in [
        (format!("{missing}/edit"), 404, "Document not found."),
        (
            format!("{missing}/delete-confirm"),
            404,
            "Document not found.",
        ),
        (missing.clone(), 404, "Document not found."),
        (
            "/db/shop/orders/docs/garbage/edit".to_string(),
            404,
            "Bad document id token",
        ),
    ] {
        let response = app.handle(&htmx("GET", &url, &[]));
        assert_eq!(response.status, status, "{url}");
        assert_eq!(response.header("HX-Retarget"), Some("#modal"), "{url}");
        let html = response.body_text();
        assert!(
            html.contains("<h2 id=\"modal-title\">Not done</h2>"),
            "{url}"
        );
        assert!(html.contains(says), "{url}: {html}");
        assert!(!html.contains("<aside class=\"sidebar\">"), "{url}");
        // Not from htmx: the error page.
        let page = app.handle(&authed(&url));
        assert_eq!(page.status, status, "{url}");
        assert_chrome(&page.body_text());
    }
    for (method, url) in [
        ("POST", "/db/shop/orders/docs/garbage"),
        ("DELETE", "/db/shop/orders/docs/garbage"),
    ] {
        let fields: &[(&str, &str)] = if method == "POST" {
            &[("body", "{}")]
        } else {
            &[]
        };
        let response = app.handle(&htmx(method, url, fields));
        assert_eq!(response.status, 404, "{method}");
        assert!(response.body_text().contains("Bad document id token"));
    }
    assert_eq!(writes_run(&fake), Vec::<String>::new());
}

/// A method, an address and the fields of its form.
type WriteRoute = (&'static str, String, Vec<(&'static str, &'static str)>);

/// Every route that changes something.
fn write_routes() -> Vec<WriteRoute> {
    let doc = format!("/db/shop/orders/docs/{}", token_of(1));
    vec![
        (
            "POST",
            "/insert".to_string(),
            vec![
                ("db", "shop"),
                ("coll", "orders"),
                ("docs", "{\"_id\": 50}"),
            ],
        ),
        (
            "POST",
            "/db/shop/collections".to_string(),
            vec![("name", "made")],
        ),
        (
            "POST",
            "/db/shop/orders/collmod".to_string(),
            vec![("changes", "{\"validationLevel\": \"off\"}")],
        ),
        (
            "POST",
            "/db/shop/orders/rename".to_string(),
            vec![("target", "renamed")],
        ),
        (
            "POST",
            doc.clone(),
            vec![("body", "{\"label\": \"forged\"}")],
        ),
        ("DELETE", doc, vec![]),
        (
            "POST",
            "/db/shop/orders/indexes".to_string(),
            vec![("key", "{\"forged\": 1}")],
        ),
        (
            "DELETE",
            "/db/shop/orders/indexes/qty_1".to_string(),
            vec![],
        ),
        (
            "POST",
            "/query/find".to_string(),
            vec![("db", "shop"), ("coll", "orders")],
        ),
        (
            "POST",
            "/query/aggregate".to_string(),
            vec![("db", "shop"), ("coll", "orders"), ("pipeline", "[]")],
        ),
        (
            "POST",
            "/query/runCommand".to_string(),
            vec![("db", "shop"), ("command", "{\"ping\": 1}")],
        ),
        ("DELETE", "/connections/41".to_string(), vec![]),
        ("DELETE", "/cursors/77?ns=shop.orders".to_string(), vec![]),
        (
            "POST",
            "/profiler?db=shop".to_string(),
            vec![("level", "2"), ("slowms", "5"), ("sample_rate", "1")],
        ),
        (
            "POST",
            "/users?db=shop".to_string(),
            vec![("username", "forged"), ("password", "forged-pw")],
        ),
        (
            "POST",
            "/users/shop/forged/password".to_string(),
            vec![("password", "forged-pw-2"), ("confirm", "forged-pw-2")],
        ),
        (
            "POST",
            "/users/shop/forged/roles".to_string(),
            vec![("more_roles", "[\"read\"]")],
        ),
        ("DELETE", "/users/shop/forged".to_string(), vec![]),
        (
            "POST",
            "/roles?db=shop".to_string(),
            vec![("name", "forged")],
        ),
        (
            "POST",
            "/roles/shop/forged".to_string(),
            vec![("privileges", "[]"), ("roles", "[]")],
        ),
        ("DELETE", "/roles/shop/forged".to_string(), vec![]),
        ("POST", "/maintenance/fsync".to_string(), vec![]),
        ("POST", "/maintenance/prune-oplog".to_string(), vec![]),
        ("POST", "/maintenance/prune-ttl".to_string(), vec![]),
        (
            "POST",
            "/maintenance/validate".to_string(),
            vec![("db", "shop"), ("coll", "orders")],
        ),
        (
            "POST",
            "/maintenance/compact".to_string(),
            vec![("db", "shop"), ("coll", "orders"), ("force", "true")],
        ),
        (
            "DELETE",
            "/maintenance/databases/forged".to_string(),
            vec![],
        ),
        (
            "DELETE",
            "/maintenance/collections/shop/forged".to_string(),
            vec![],
        ),
        (
            "POST",
            "/backup/archive".to_string(),
            vec![("output_path", "/backups/forged.tar.gz")],
        ),
        (
            "POST",
            "/backup/restore-archive".to_string(),
            vec![
                ("archive_path", "/backups/forged.tar.gz"),
                ("target_dir", "/restore/forged"),
            ],
        ),
        (
            "POST",
            "/backup/base-snapshot".to_string(),
            vec![("archive_dir", "/pitr/forged")],
        ),
    ]
}

fn request_for(method: &str, url: &str, fields: &[(&str, &str)]) -> Request {
    if method == "POST" {
        Request::post(url, fields)
    } else {
        Request::new(method, url)
    }
}

#[test]
fn a_write_that_carries_only_cookies_is_refused_on_every_write_route() {
    let fake = Fake::with(&[("shop", "orders", numbered(2))]);
    let app = app(&fake);
    let before = stored(&fake, "shop", "orders");
    for (method, url, fields) in write_routes() {
        // What another site's form or script, run in the operator's
        // browser, can send: the right address and fields, and the
        // browser's cookies.
        let forged = request_for(method, &url, &fields).with_header("Cookie", TOKEN_COOKIE);
        // The token in the address is the cookie's equal, not the form's.
        let with_token = match url.contains('?') {
            true => format!("{url}&t=test-token"),
            false => format!("{url}?t=test-token"),
        };
        let by_query =
            request_for(method, &with_token, &fields).with_header("Cookie", TOKEN_COOKIE);
        let wrong = request_for(method, &url, &fields)
            .with_header("Cookie", TOKEN_COOKIE)
            .with_header("X-Admin-Token", "guess");
        // With the token, and the browser saying it is another site's.
        let cross_site = request_for(method, &url, &fields)
            .with_header("Cookie", TOKEN_COOKIE)
            .with_header("X-Admin-Token", TOKEN)
            .with_header("Sec-Fetch-Site", "cross-site");
        let other_origin = request_for(method, &url, &fields)
            .with_header("Cookie", TOKEN_COOKIE)
            .with_header("X-Admin-Token", TOKEN)
            .with_header("Host", "127.0.0.1:8081")
            .with_header("Origin", "http://evil.example");
        for (what, request) in [
            ("cookies only", forged),
            ("?t=", by_query),
            ("cross-site", cross_site),
            ("origin", other_origin),
        ] {
            let response = app.handle(&request);
            // No reply to a write holds a password that was sent with it.
            assert!(
                !response.body_text().contains("forged-pw"),
                "{method} {url}"
            );
            assert_eq!(response.status, 403, "{method} {url}: {what}");
            assert!(
                response.body_text().contains("This request was refused"),
                "{method} {url}: {what}"
            );
        }
        // A wrong token in the header is a wrong token, whatever the cookie.
        assert_eq!(app.handle(&wrong).status, 401, "{method} {url}");
        // With no token anywhere it does not get as far as that.
        assert_eq!(app.handle(&request_for(method, &url, &fields)).status, 401);
    }
    assert!(
        fake.seen.lock().unwrap().is_empty(),
        "a refused write ran a command: {:?}",
        fake.seen.lock().unwrap()
    );
    assert_eq!(stored(&fake, "shop", "orders"), before);

    // The same requests from the console's own page go through: the hidden
    // field of a plain form, or the header htmx sends.
    for (method, url, fields) in write_routes() {
        let own = if method == "POST" && !url.contains("/docs/") && !url.ends_with("/indexes") {
            form(&url, &fields)
        } else {
            htmx(method, &url, &fields)
                .with_header("Host", "127.0.0.1:8081")
                .with_header("Origin", "http://127.0.0.1:8081")
                .with_header("Sec-Fetch-Site", "same-origin")
        };
        let response = app.handle(&own);
        assert_ne!(response.status, 403, "{method} {url}");
        assert_ne!(response.status, 401, "{method} {url}");
        assert_ne!(response.status, 405, "{method} {url}");
    }
    assert!(!writes_run(&fake).is_empty());
}

#[test]
fn an_address_asked_with_a_method_it_does_not_take_is_405_and_names_the_ones_it_does() {
    let fake = Fake::with(&[("shop", "orders", numbered(1))]);
    let app = app(&fake);
    let doc = format!("/db/shop/orders/docs/{}", token_of(1));
    for (method, url, allow) in [
        ("PUT", "/insert", "GET, HEAD, POST"),
        ("DELETE", "/insert", "GET, HEAD, POST"),
        ("PUT", "/db/shop/collections", "GET, HEAD, POST"),
        ("DELETE", "/db/shop/collections", "GET, HEAD, POST"),
        ("GET", "/db/shop/orders/collmod", "POST"),
        ("HEAD", "/db/shop/orders/rename", "POST"),
        ("DELETE", "/db/shop/orders/rename", "POST"),
        ("PUT", doc.as_str(), "GET, HEAD, POST, DELETE"),
        ("PATCH", doc.as_str(), "GET, HEAD, POST, DELETE"),
        ("GET", "/logout", "POST"),
        ("PUT", "/login", "GET, HEAD, POST"),
        // Addresses that are only read, and ones that are nothing.
        ("POST", "/db/shop/orders", "GET, HEAD"),
        ("DELETE", "/db/shop", "GET, HEAD"),
        ("POST", "/insert/_collections", "GET, HEAD"),
        ("POST", &format!("{doc}/edit"), "GET, HEAD"),
        ("DELETE", &format!("{doc}/delete-confirm"), "GET, HEAD"),
        ("POST", "/db/shop/orders/docs", "GET, HEAD"),
        ("POST", "/nowhere", "GET, HEAD"),
        ("PUT", "/db/shop/orders/indexes", "GET, HEAD, POST"),
        ("DELETE", "/db/shop/orders/indexes", "GET, HEAD, POST"),
        ("POST", "/db/shop/orders/indexes/_rows", "GET, HEAD, DELETE"),
        ("GET", "/db/shop/orders/indexes/qty_1", "DELETE"),
        ("POST", "/db/shop/orders/indexes/qty_1", "DELETE"),
        (
            "POST",
            "/db/shop/orders/indexes/qty_1/drop-confirm",
            "GET, HEAD",
        ),
        ("POST", "/db/shop/orders/explain", "GET, HEAD"),
        ("POST", "/query", "GET, HEAD"),
        ("GET", "/query/find", "POST"),
        ("HEAD", "/query/aggregate", "POST"),
        ("DELETE", "/query/runCommand", "POST"),
        ("POST", "/query/_collections", "GET, HEAD"),
        ("DELETE", "/query/history/h1", "GET, HEAD"),
        ("POST", "/connections", "GET, HEAD"),
        ("DELETE", "/connections/_rows", "GET, HEAD"),
        ("GET", "/connections/41", "DELETE"),
        ("POST", "/connections/41", "DELETE"),
        ("POST", "/connections/41/kill-confirm", "GET, HEAD"),
        ("POST", "/cursors", "GET, HEAD"),
        ("GET", "/cursors/77", "DELETE"),
        ("DELETE", "/cursors/77/kill-confirm", "GET, HEAD"),
        ("POST", "/logs", "GET, HEAD"),
        ("POST", "/logs/_lines", "GET, HEAD"),
        ("POST", "/oplog", "GET, HEAD"),
        ("DELETE", "/oplog/_rows", "GET, HEAD"),
        ("DELETE", "/profiler", "GET, HEAD, POST"),
        ("PUT", "/users", "GET, HEAD, POST"),
        ("DELETE", "/users", "GET, HEAD, POST"),
        ("DELETE", "/users/admin/ann/password", "GET, HEAD, POST"),
        ("PUT", "/users/admin/ann/roles", "GET, HEAD, POST"),
        ("GET", "/users/admin/ann", "DELETE"),
        ("POST", "/users/admin/ann", "DELETE"),
        ("POST", "/users/admin/ann/drop-confirm", "GET, HEAD"),
        ("DELETE", "/roles", "GET, HEAD, POST"),
        ("GET", "/roles/admin/auditor", "POST, DELETE"),
        ("PUT", "/roles/admin/auditor", "POST, DELETE"),
        ("POST", "/roles/admin/auditor/edit", "GET, HEAD"),
        ("DELETE", "/roles/admin/auditor/drop-confirm", "GET, HEAD"),
        ("POST", "/maintenance", "GET, HEAD"),
        ("GET", "/maintenance/fsync", "POST"),
        ("DELETE", "/maintenance/prune-oplog", "POST"),
        ("GET", "/maintenance/prune-ttl", "POST"),
        ("GET", "/maintenance/validate", "POST"),
        ("PUT", "/maintenance/compact", "POST"),
        ("GET", "/maintenance/databases/shop", "DELETE"),
        ("POST", "/maintenance/databases/shop", "DELETE"),
        (
            "POST",
            "/maintenance/databases/shop/drop-confirm",
            "GET, HEAD",
        ),
        ("POST", "/maintenance/drop-collection", "GET, HEAD"),
        ("GET", "/maintenance/collections/shop/orders", "DELETE"),
        ("POST", "/maintenance/collections/shop/orders", "DELETE"),
        ("POST", "/backup", "GET, HEAD"),
        ("POST", "/db/shop/orders/schema", "GET, HEAD"),
        ("DELETE", "/db/shop/orders/geo", "GET, HEAD"),
        ("GET", "/backup/archive", "POST"),
        ("DELETE", "/backup/restore-archive", "POST"),
        ("GET", "/backup/base-snapshot", "POST"),
    ] {
        let request = Request::new(method, url)
            .with_header("X-Admin-Token", TOKEN)
            .with_header("Cookie", TOKEN_COOKIE);
        let response = app.handle(&request);
        assert_eq!(response.status, 405, "{method} {url}");
        assert_eq!(response.header("Allow"), Some(allow), "{method} {url}");
        assert_chrome(&response.body_text());
    }
    assert!(
        fake.seen.lock().unwrap().is_empty(),
        "a refused method ran a command"
    );
    // A collection may be called `collections`: its page is still its page.
    let fake = Fake::with(&[("shop", "collections", numbered(1))]);
    let page = crate::app(&fake).handle(&authed("/db/shop/collections"));
    assert_eq!(page.status, 200);
    assert!(page.body_text().contains("row-1"));
}

#[test]
fn with_access_control_a_write_needs_a_session_and_is_the_users_own() {
    let fake = shop_and_hr();
    let app = app(&fake);
    let before = stored(&fake, "shop", "orders");

    // The token and no session: to the login, and nothing is written.
    for (method, url, fields) in write_routes() {
        let plain = if method == "POST" {
            form(&url, &fields)
        } else {
            request_for(method, &url, &fields)
                .with_header("Cookie", TOKEN_COOKIE)
                .with_header("X-Admin-Token", TOKEN)
        };
        let response = app.handle(&plain);
        assert_eq!(response.status, 303, "{method} {url}");
        assert_eq!(response.header("Location"), Some("/login"));
        let from_htmx = app.handle(&htmx(method, &url, &fields));
        assert_eq!(from_htmx.status, 401, "{method} {url}");
        assert_eq!(from_htmx.header("HX-Redirect"), Some("/login"));
    }
    assert!(fake.ran("saslStart").is_empty());
    assert_eq!(writes_run(&fake), Vec::<String>::new());
    assert_eq!(stored(&fake, "shop", "orders"), before);

    // A session without the token in the form is still refused.
    let reader = log_in(&app, "reader", "reader-pw");
    let cookies = format!("{TOKEN_COOKIE}; {SESSION}={reader}");
    for (method, url, fields) in write_routes() {
        let forged = request_for(method, &url, &fields).with_header("Cookie", &cookies);
        assert_eq!(app.handle(&forged).status, 403, "{method} {url}");
    }
    assert_eq!(writes_run(&fake), Vec::<String>::new());

    // `reader` may read `shop`: each write is the server's refusal, shown
    // with a 403, on the page or in the modal the request came from.
    // (A query is a read, which `reader` may run: see the query tests.)
    // (So is killing a cursor of a database the user reads.)
    let changes = write_routes()
        .into_iter()
        .filter(|(_, url, _)| !url.starts_with("/query/") && !url.starts_with("/cursors/"));
    for (method, url, fields) in changes {
        // A modal's own form: a user's password or roles, a role's editor.
        let in_a_modal = url.starts_with("/users/") || url.starts_with("/roles/");
        let on_a_page = method == "POST" && !url.contains("/docs/") && !in_a_modal;
        let request = if on_a_page {
            form(&url, &fields)
        } else if in_a_modal {
            htmx(method, &url, &fields)
        } else if method == "POST" {
            // The editor's save: with the fingerprint of what it read.
            let html = app
                .handle(&visit(&format!("{url}/edit"), &reader).with_header("HX-Request", "true"))
                .body_text();
            let loaded = hidden(&html, "loaded");
            htmx(
                method,
                &url,
                &[("body", "{\"label\": \"mine\"}"), ("loaded", &loaded)],
            )
        } else {
            htmx(method, &url, &fields)
        }
        .with_header("Cookie", &cookies);
        let response = app.handle(&request);
        assert_eq!(
            response.status,
            403,
            "{method} {url}: {}",
            response.body_text()
        );
        let html = response.body_text();
        assert!(
            html.contains("<div class=\"error\">not authorized on "),
            "{method} {url}: {html}"
        );
        assert!(!html.contains("forged-pw"), "{method} {url}: {html}");
        assert_eq!(response.header("Location"), None);
        assert_eq!(response.header("HX-Trigger"), None);
        assert_eq!(response.header("HX-Refresh"), None);
        if on_a_page {
            assert_chrome(&html);
            assert!(html.contains("reader@admin"));
        } else {
            assert_eq!(response.header("HX-Retarget"), Some("#modal"));
        }
    }
    assert_eq!(stored(&fake, "shop", "orders"), before);
    assert!(!fake
        .data
        .lock()
        .unwrap()
        .contains_key(&("shop".to_string(), "made".to_string())));

    // `root` may: the same requests are carried out.
    let root = log_in(&app, "root", "root-pw");
    let cookies = format!("{TOKEN_COOKIE}; {SESSION}={root}");
    let inserted = app.handle(
        &form(
            "/insert",
            &[
                ("db", "shop"),
                ("coll", "orders"),
                ("docs", "{\"_id\": 50}"),
            ],
        )
        .with_header("Cookie", &cookies),
    );
    assert_eq!(inserted.status, 200, "{}", inserted.body_text());
    assert!(inserted.body_text().contains("root@admin"));
    let deleted = app.handle(
        &htmx(
            "DELETE",
            &format!("/db/shop/orders/docs/{}", token_of(1)),
            &[],
        )
        .with_header("Cookie", &cookies),
    );
    assert_eq!(deleted.status, 200);
    let ids: Vec<i32> = stored(&fake, "shop", "orders")
        .iter()
        .map(|d| d.get_i32("_id").unwrap())
        .collect();
    assert_eq!(ids, [2, 3, 50]);
}

#[test]
fn hostile_text_on_the_write_pages_is_escaped() {
    let markup = "<img src=x onerror=alert(1)>";
    let fake = Fake::with(&[("shop", markup, vec![doc! {"_id": markup, "v": markup}])]);
    let app = app(&fake);

    // In a notice, which comes from the address.
    let notice = app
        .handle(&authed(
            "/db/shop?notice=%3Cscript%3Ealert(1)%3C%2Fscript%3E",
        ))
        .body_text();
    assert!(
        notice.contains("<div class=\"notice\">&lt;script&gt;alert(1)&lt;&#x2f;script&gt;</div>")
    );
    assert_no_markup_from_names(&notice);
    // The forms' addresses name the collection as one path segment.
    assert!(
        notice.contains("action=\"/db/shop/%3Cimg%20src%3Dx%20onerror%3Dalert%281%29%3E/rename\"")
    );

    // In a name the server refused, and in its message.
    let refused = app
        .handle(&form("/db/shop/collections", &[("name", markup)]))
        .body_text();
    assert!(refused.contains("already exists."));
    assert_no_markup_from_names(&refused);

    // In the insert page's form and its errors.
    let insert = app
        .handle(&form(
            "/insert",
            &[
                ("db", markup),
                ("coll", "</script><script>alert(1)</script>"),
                ("docs", markup),
            ],
        ))
        .body_text();
    assert_no_markup_from_names(&insert);
    assert!(!insert.contains("</script><script>"), "{insert}");

    // In the editor, the delete modal and the saved row.
    let segment = "%3Cimg%20src%3Dx%20onerror%3Dalert%281%29%3E";
    let url = format!("/db/shop/{segment}/docs/{}", token_of(markup));
    let editor = app
        .handle(&htmx("GET", &format!("{url}/edit"), &[]))
        .body_text();
    assert_no_markup_from_names(&editor);
    let confirm = app
        .handle(&htmx("GET", &format!("{url}/delete-confirm"), &[]))
        .body_text();
    assert_no_markup_from_names(&confirm);
    let saved = app.handle(&htmx(
        "POST",
        &url,
        &[
            ("body", &editor_text(&editor)),
            ("loaded", &hidden(&editor, "loaded")),
        ],
    ));
    assert_eq!(saved.status, 200, "{}", saved.body_text());
    assert_no_markup_from_names(&saved.body_text());
    let refused = app
        .handle(&htmx("POST", &url, &[("body", markup), ("loaded", "x")]))
        .body_text();
    assert_no_markup_from_names(&refused);
}

#[test]
fn only_a_request_with_the_token_is_read_at_length() {
    let fake = Fake::with(&[]);
    let app = app(&fake);
    let small = 64 * 1024;
    let large = 32 * 1024 * 1024;
    for (request, most) in [
        (Request::new("POST", "/insert"), small),
        (Request::new("POST", "/login"), small),
        (Request::new("POST", "/insert?t=guess"), small),
        (
            Request::new("POST", "/insert").with_header("X-Admin-Token", "guess"),
            small,
        ),
        (
            Request::new("POST", "/insert").with_header("Cookie", "secantus-admin-token=guess"),
            small,
        ),
        (
            Request::new("POST", "/insert").with_header("X-Admin-Token", TOKEN),
            large,
        ),
        (
            Request::new("POST", "/insert").with_header("Cookie", TOKEN_COOKIE),
            large,
        ),
    ] {
        assert_eq!(app.most_body(&request), most, "{}", request.path);
    }
}

#[test]
fn a_large_document_goes_through_the_listener_with_the_token_and_not_without() {
    let fake = Fake::with(&[]);
    let options = AdminOptions {
        bind: "127.0.0.1".to_string(),
        port: 0,
    };
    let mut server =
        AdminServer::start_with_token(&options, fake.clone(), TOKEN.to_string()).unwrap();
    let address = server.address();
    // 200 KiB of text in one field: more than a login form may be.
    let text = "x".repeat(200 * 1024);
    let body = format!(
        "admin_token={TOKEN}&db=shop&coll=big&docs=%7B%22_id%22%3A1%2C%22text%22%3A%22{text}%22%7D"
    );
    let post = |extra: &str| {
        exchange(
            address,
            &format!(
                "POST /insert HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\
                 Content-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\n\
                 {extra}\r\n{body}",
                body.len()
            ),
        )
    };
    let (status, _) = post("");
    assert_eq!(status, 413, "no token: not read");
    assert_eq!(stored(&fake, "shop", "big"), Vec::<Document>::new());
    let (status, page) = post(&format!("Cookie: {TOKEN_COOKIE}\r\n"));
    assert_eq!(status, 200, "{}", &page[..page.len().min(600)]);
    assert_eq!(
        stored(&fake, "shop", "big")[0]
            .get_str("text")
            .map(str::len),
        Ok(200 * 1024)
    );
    server.stop();
}

// ---- slice 3: indexes and explain ------------------------------------

/// `shop.orders` with `n` documents, each with a `qty`, and two indexes.
fn indexed(n: i32) -> Arc<Fake> {
    let docs = (1..=n).map(|i| doc! {"_id": i, "qty": i % 7}).collect();
    let fake = Fake::with(&[("shop", "orders", docs)]);
    fake.indexes.lock().unwrap().insert(
        ("shop".to_string(), "orders".to_string()),
        vec![
            doc! {"v": 2, "key": {"qty": 1}, "name": "qty_1"},
            doc! {"v": 2, "key": {"name": 1, "loc": "2dsphere"}, "name": "by name", "unique": true,
            "sparse": true, "partialFilterExpression": {"qty": {"$gt": 1}},
            "expireAfterSeconds": 3600, "collation": {"locale": "en", "strength": 2}},
        ],
    );
    fake
}

fn index_names(fake: &Fake) -> Vec<String> {
    fake.indexes
        .lock()
        .unwrap()
        .get(&("shop".to_string(), "orders".to_string()))
        .map(|all| {
            all.iter()
                .map(|index| index.get_str("name").unwrap().to_string())
                .collect()
        })
        .unwrap_or_default()
}

/// Where a change made from a modal sends the browser: the listing of the
/// database in `path` (`/users/{db}/...` or `/roles/{db}/...`).
fn listing(path: &str) -> String {
    let mut parts = path.trim_start_matches('/').split('/');
    let (page, db) = (parts.next().unwrap(), parts.next().unwrap());
    format!("/{page}?db={db}")
}

/// The text between `open` and `close`, first occurrence.
fn between<'a>(html: &'a str, open: &str, close: &str) -> &'a str {
    html.split(open)
        .nth(1)
        .unwrap_or_else(|| panic!("no {open} in {html}"))
        .split(close)
        .next()
        .unwrap()
}

#[test]
fn the_indexes_page_lists_each_index_with_its_key_and_flags() {
    let fake = indexed(3);
    let app = app(&fake);
    let response = app.handle(&authed("/db/shop/orders/indexes"));
    assert_eq!(response.status, 200);
    let html = response.body_text();
    assert_chrome(&html);
    assert!(html.contains("Indexes on shop.orders"), "{html}");
    for cell in [
        "<code>_id_</code>",
        "<code>{ _id: 1 }</code>",
        "<code>qty_1</code>",
        "<code>{ qty: 1 }</code>",
        "<code>by name</code>",
        "<code>{ name: 1, loc: &quot;2dsphere&quot; }</code>",
    ] {
        assert!(html.contains(cell), "no {cell} in {html}");
    }
    let badges: Vec<&str> = html
        .split("<span class=\"badge\">")
        .skip(1)
        .map(|rest| rest.split('<').next().unwrap())
        .collect();
    assert_eq!(
        badges,
        [
            "unique",
            "sparse",
            "partial",
            "TTL 3600s",
            "collation en&#x2f;2",
            "2dsphere"
        ]
    );
    // `_id_` cannot be dropped, and is not offered; the others are, and a
    // name goes into the address encoded.
    assert_eq!(
        hx_gets(&html),
        [
            "/db/shop/orders/indexes/_rows",
            "/db/shop/orders/indexes/qty_1/drop-confirm",
            "/db/shop/orders/indexes/by%20name/drop-confirm",
        ]
    );
    // The create form posts with the token, by htmx or without it.
    assert!(html.contains("hx-post=\"/db/shop/orders/indexes\""));
    assert!(html.contains("action=\"/db/shop/orders/indexes\""));
    assert!(html.contains("name=\"admin_token\" value=\"test-token\""));
    assert!(html.contains("<div id=\"modal\"></div>"));

    // The table's body alone, for the refresh after a change.
    let rows = app.handle(&authed("/db/shop/orders/indexes/_rows"));
    assert_eq!(rows.status, 200);
    let body = rows.body_text();
    assert!(body.trim_start().starts_with("<tbody"), "{body}");
    assert!(body.contains("hx-trigger=\"indexes-changed from:body\""));
    assert!(!body.contains("<html"));
    assert_eq!(body.matches("<tr>").count(), 3);

    // A collection that is not there has none, and that is not an error.
    let none = app.handle(&authed("/db/shop/nothing/indexes"));
    assert_eq!(none.status, 200);
    assert!(none
        .body_text()
        .contains("No indexes (collection may not exist)."));
    assert!(writes_run(&fake).is_empty());

    // A refusal to list them is said on the page.
    fake.fault("listIndexes", Fault::Refuse("listing is <off>"));
    let refused = app.handle(&authed("/db/shop/orders/indexes"));
    assert_eq!(refused.status, 502);
    assert!(refused
        .body_text()
        .contains("<div class=\"error\">listing is &lt;off&gt;</div>"));
}

#[test]
fn an_index_is_created_with_the_options_as_given() {
    let fake = indexed(3);
    let app = app(&fake);
    let url = "/db/shop/orders/indexes";
    let response = app.handle(&htmx(
        "POST",
        url,
        &[
            ("key", "{\"b\": 1, \"a\": -1}"),
            ("name", ""),
            ("unique", "true"),
            ("partial", "{\"qty\": {\"$gt\": {\"$numberLong\": \"5\"}}}"),
            ("ttl_seconds", "60"),
            ("collation", "{\"locale\": \"fr\"}"),
            ("options", "{\"hidden\": true}"),
        ],
    ));
    assert_eq!(response.status, 200, "{}", response.body_text());
    assert_eq!(response.body_text(), "");
    assert_eq!(response.header("HX-Trigger"), Some("indexes-changed"));
    // What the server was asked: the key in its order, the options that
    // were filled in and no others, and the name a driver would give.
    assert_eq!(
        fake.ran("createIndexes"),
        [doc! {"createIndexes": "orders", "indexes": [{
            "key": {"b": 1, "a": -1}, "name": "b_1_a_-1", "unique": true,
            "partialFilterExpression": {"qty": {"$gt": 5_i64}}, "collation": {"locale": "fr"},
            "expireAfterSeconds": 60, "hidden": true,
        }]}]
    );
    // (Field order is compared too: the server quotes a spec as sent.)
    let sent = fake.ran("createIndexes")[0].get_array("indexes").unwrap()[0].clone();
    let fields: Vec<&str> = sent
        .as_document()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        fields,
        [
            "key",
            "name",
            "unique",
            "partialFilterExpression",
            "collation",
            "expireAfterSeconds",
            "hidden"
        ]
    );
    assert_eq!(index_names(&fake), ["qty_1", "by name", "b_1_a_-1"]);

    // A name is the operator's, untrimmed; a kind of index is the key's.
    let named = app.handle(&htmx(
        "POST",
        url,
        &[("key", "{\"loc\": \"2dsphere\"}"), ("name", " where ")],
    ));
    assert_eq!(named.status, 200);
    assert_eq!(
        fake.ran("createIndexes")[1],
        doc! {"createIndexes": "orders",
        "indexes": [{"key": {"loc": "2dsphere"}, "name": " where "}]}
    );

    // Without script the form posts itself, and the reply is the page.
    let plain = app.handle(&form(url, &[("key", "{\"c\": 1}")]));
    assert_eq!(plain.status, 303);
    assert_eq!(plain.header("Location"), Some("/db/shop/orders/indexes"));
    assert_eq!(index_names(&fake).last().unwrap(), "c_1");
}

#[test]
fn an_index_the_server_refuses_or_the_form_mistypes_is_said_and_nothing_is_reported_done() {
    let fake = indexed(3);
    let app = app(&fake);
    let url = "/db/shop/orders/indexes";
    // This server has no text indexes: it says so, and its words are shown.
    let refused = app.handle(&htmx("POST", url, &[("key", "{\"body\": \"text\"}")]));
    assert_eq!(refused.status, 400);
    assert_eq!(
        refused.body_text(),
        "text indexes are <not> supported by this server"
    );
    assert!(refused.content_type.starts_with("text/plain"));
    assert_eq!(refused.header("HX-Trigger"), None);
    // The same without script: the page, the message escaped, the form
    // as it was typed.
    let page = app.handle(&form(
        url,
        &[
            ("key", "{\"body\": \"text\"}"),
            ("name", "<b>n</b>"),
            ("sparse", "true"),
        ],
    ));
    assert_eq!(page.status, 400);
    let html = page.body_text();
    assert_chrome(&html);
    assert!(html.contains(
        "<div class=\"error\">text indexes are &lt;not&gt; supported by this server</div>"
    ));
    assert!(html.contains("{&quot;body&quot;: &quot;text&quot;}</textarea>"));
    assert!(html.contains("value=\"&lt;b&gt;n&lt;&#x2f;b&gt;\""));
    assert!(html.contains("name=\"sparse\" value=\"true\" checked"));
    assert!(!html.contains("name=\"unique\" value=\"true\" checked"));
    assert_eq!(index_names(&fake), ["qty_1", "by name"]);
    assert_eq!(fake.ran("createIndexes").len(), 2);

    // What is wrong with the form is said without asking the server.
    for (fields, said) in [
        (vec![], "Key spec is required."),
        (
            vec![("key", "{}")],
            "Key spec must be a non-empty JSON object.",
        ),
        (vec![("key", "[1]")], "Key spec must be a JSON object."),
        (
            vec![("key", "{\"a\": 1}"), ("ttl_seconds", "x")],
            "TTL must be a whole number of seconds.",
        ),
        (
            vec![("key", "{\"a\": 1}"), ("partial", "7")],
            "Partial filter must be a JSON object.",
        ),
        (
            vec![("key", "{\"a\": 1}"), ("collation", "[]")],
            "Collation must be a JSON object.",
        ),
    ] {
        let response = app.handle(&htmx("POST", url, &fields));
        assert_eq!(response.status, 400, "{fields:?}");
        assert_eq!(response.body_text(), said, "{fields:?}");
    }
    assert_eq!(fake.ran("createIndexes").len(), 2);
}

#[test]
fn an_index_is_dropped_after_its_name_is_typed() {
    let fake = indexed(3);
    let app = app(&fake);
    let modal = app.handle(
        &authed("/db/shop/orders/indexes/by%20name/drop-confirm").with_header("HX-Request", "true"),
    );
    assert_eq!(modal.status, 200);
    let html = modal.body_text();
    assert!(!html.contains("<html"));
    assert!(html.contains("data-confirm=\"by name\""));
    assert!(html.contains("x-bind:disabled=\"confirm !== $root.dataset.confirm\""));
    assert!(html.contains("hx-delete=\"/db/shop/orders/indexes/by%20name\""));
    assert!(html.contains("<code>shop.orders</code>"));
    assert!(fake.ran("dropIndexes").is_empty());

    let dropped = app.handle(&htmx("DELETE", "/db/shop/orders/indexes/by%20name", &[]));
    assert_eq!(dropped.status, 200, "{}", dropped.body_text());
    assert_eq!(dropped.body_text(), "");
    assert_eq!(dropped.header("HX-Trigger"), Some("indexes-changed"));
    assert_eq!(
        fake.ran("dropIndexes"),
        [doc! {"dropIndexes": "orders", "index": "by name"}]
    );
    assert_eq!(index_names(&fake), ["qty_1"]);

    // One that is not there: the server's words, in the error modal.
    let missing = app.handle(&htmx("DELETE", "/db/shop/orders/indexes/nope", &[]));
    assert_eq!(missing.status, 400);
    assert_eq!(missing.header("HX-Retarget"), Some("#modal"));
    assert_eq!(missing.header("HX-Trigger"), None);
    assert!(missing
        .body_text()
        .contains("<div class=\"error\">index not found with name [nope]</div>"));

    // `_id_` is not offered, and the server refuses it if asked anyway.
    let confirm = app.handle(&authed("/db/shop/orders/indexes/_id_/drop-confirm"));
    assert_eq!(confirm.status, 400);
    assert!(confirm
        .body_text()
        .contains("The _id_ index cannot be dropped."));
    let id = app.handle(&htmx("DELETE", "/db/shop/orders/indexes/_id_", &[]));
    assert_eq!(id.status, 400);
    assert!(id.body_text().contains("cannot drop _id index"));

    // `*` is not a name: to dropIndexes it is every index. Never sent.
    let every = app.handle(&htmx("DELETE", "/db/shop/orders/indexes/*", &[]));
    assert_eq!(every.status, 400);
    assert!(every.body_text().contains("is not an index&#x27;s name"));
    assert_eq!(fake.ran("dropIndexes").len(), 3);
    assert_eq!(index_names(&fake), ["qty_1"]);
}

#[test]
fn an_index_name_with_a_quote_in_it_is_data_in_the_drop_modal_never_script() {
    let name = "x' || alert(1) || '<img src=x onerror=alert(2)>\"";
    let fake = indexed(1);
    fake.indexes
        .lock()
        .unwrap()
        .get_mut(&("shop".to_string(), "orders".to_string()))
        .unwrap()
        .push(doc! {"v": 2, "key": {"<b>k</b>": 1}, "name": name});
    let app = app(&fake);
    let page = app.handle(&authed("/db/shop/orders/indexes")).body_text();
    assert!(!page.contains("<img src=x"), "{page}");
    assert!(!page.contains("<b>k</b>"), "{page}");
    assert!(page.contains("&lt;b&gt;k&lt;&#x2f;b&gt;: 1"));
    let confirm = hx_gets(&page)
        .into_iter()
        .rfind(|url| url.ends_with("/drop-confirm"))
        .expect("the hostile index is offered for dropping");
    // The address holds the name encoded: no quote, no angle bracket.
    assert!(!confirm.contains(['\'', '"', '<', '>', ' ']), "{confirm}");
    let html = app
        .handle(&authed(&confirm).with_header("HX-Request", "true"))
        .body_text();
    assert!(!html.contains("<img src=x"), "{html}");
    assert!(!html.contains("alert(1) || '"), "{html}");
    // The name is in an attribute and in text, escaped; the expression
    // that compares it holds no part of it.
    assert_eq!(unescape(between(&html, "data-confirm=\"", "\"")), name);
    assert!(html.contains("x-bind:disabled=\"confirm !== $root.dataset.confirm\""));
    for attribute in ["x-data=\"", "@click=\"", "x-init=\"", "x-bind:disabled=\""] {
        for expression in html.split(attribute).skip(1) {
            let expression = expression.split('"').next().unwrap();
            assert!(!expression.contains("alert"), "{expression}");
        }
    }
    // And it drops the index of that name.
    let delete = between(&html, "hx-delete=\"", "\"");
    let dropped = app.handle(&htmx("DELETE", delete, &[]));
    assert_eq!(dropped.status, 200, "{}", dropped.body_text());
    assert_eq!(fake.ran("dropIndexes")[0].get_str("index"), Ok(name));
}

#[test]
fn the_explain_page_shows_the_plan_its_summary_and_the_whole_reply() {
    let fake = indexed(20);
    let app = app(&fake);
    let response = app.handle(&authed(
        "/db/shop/orders/explain?filter=%7B%22qty%22%3A+3%7D&sort=%7B%22_id%22%3A+-1%7D&hint=qty_1",
    ));
    assert_eq!(response.status, 200, "{}", response.body_text());
    let html = response.body_text();
    assert_chrome(&html);
    assert_eq!(
        fake.ran("explain"),
        [
            doc! {"explain": {"find": "orders", "filter": {"qty": 3}, "sort": {"_id": -1},
            "hint": "qty_1"}, "verbosity": "executionStats"}
        ]
    );
    // The form keeps what was asked.
    assert!(html.contains("{&quot;qty&quot;: 3}</textarea>"));
    assert!(html.contains(">qty_1</textarea>"));
    // The summary, each line read from the reply.
    let summary: Vec<(String, String)> = html
        .split("<th scope=\"row\">")
        .skip(1)
        .map(|row| {
            let label = row.split('<').next().unwrap().to_string();
            (label, unescape(between(row, "<code>", "</code>")))
        })
        .collect();
    let summary: Vec<(&str, &str)> = summary
        .iter()
        .map(|(l, v)| (l.as_str(), v.as_str()))
        .collect();
    assert_eq!(
        summary,
        [
            ("Winning plan", "FETCH → IXSCAN"),
            ("Index used", "qty_1"),
            ("Rejected plans", "0"),
            ("Documents returned", "3"),
            ("Keys examined", "20"),
            ("Documents examined", "20"),
            ("Execution time", "0 ms"),
            ("Explain version", "1"),
        ]
    );
    assert!(html.contains("Namespace: <code>shop.orders</code>"));
    // The plan, a line a stage, the deeper indented.
    assert!(html.contains("style=\"--depth: 0\""));
    assert!(html.contains("<span class=\"plan-stage plan-stage-fetch\">FETCH</span>"));
    assert!(html.contains("style=\"--depth: 1\""));
    assert!(html.contains("<span class=\"plan-stage plan-stage-ixscan\">IXSCAN</span>"));
    assert!(html.contains("indexName=<code>qty_1</code>"));
    // The reply itself, every type named.
    let reply = unescape(between(
        &html,
        "<pre class=\"doc-body explain-reply\">",
        "</pre>",
    ));
    let reply: serde_json::Value = serde_json::from_str(&reply).unwrap();
    assert_eq!(
        reply["executionStats"]["totalDocsExamined"],
        serde_json::json!({"$numberLong": "20"})
    );
    assert_eq!(
        reply["queryPlanner"]["winningPlan"]["inputStage"]["indexName"],
        "qty_1"
    );

    // With nothing asked it explains the whole collection: a scan.
    let all = app.handle(&authed("/db/shop/orders/explain")).body_text();
    assert!(all.contains("<span class=\"plan-stage plan-stage-collscan\">COLLSCAN</span>"));
    assert!(all.contains("<code>none</code>"));
    // A hint may be an index's key.
    app.handle(&authed("/db/shop/orders/explain?hint=%7B%22qty%22%3A+1%7D"));
    assert_eq!(
        fake.ran("explain")
            .last()
            .unwrap()
            .get_document("explain")
            .unwrap()
            .get("hint"),
        Some(&Bson::Document(doc! {"qty": 1}))
    );
}

#[test]
fn an_explain_that_is_mistyped_or_refused_says_so() {
    let fake = indexed(2);
    let app = app(&fake);
    let mistyped = app.handle(&authed("/db/shop/orders/explain?filter=%7Bnope&sort=5"));
    assert_eq!(mistyped.status, 400);
    let html = mistyped.body_text();
    assert!(html.contains("<div class=\"error\">Filter is not valid Extended JSON: "));
    assert!(html.contains("<div class=\"error\">Sort must be a JSON object.</div>"));
    assert!(!html.contains("Winning plan"));
    assert!(fake.ran("explain").is_empty());

    fake.fault(
        "explain",
        Fault::Refuse("unknown top level operator: <$nope>"),
    );
    let refused = app.handle(&authed(
        "/db/shop/orders/explain?filter=%7B%22%24nope%22%3A1%7D",
    ));
    assert_eq!(refused.status, 400);
    let html = refused.body_text();
    assert_chrome(&html);
    assert!(html.contains("<div class=\"error\">unknown top level operator: &lt;$nope&gt;</div>"));
    assert!(!html.contains("explain-reply"));
}

// ---- slice 4: the query page and its history --------------------------

/// The page's starting state, as its component reads it.
fn initial(html: &str) -> serde_json::Value {
    serde_json::from_str(&unescape(between(html, "data-initial='", "'"))).unwrap()
}

/// The result documents on a query page.
fn results(html: &str) -> Vec<serde_json::Value> {
    let Some(log) = html.split("id=\"query-results\">").nth(1) else {
        return Vec::new();
    };
    let log = log.split("</div>").next().unwrap();
    log.split("<pre class=\"doc-body\">")
        .skip(1)
        .map(|rest| serde_json::from_str(&unescape(rest.split("</pre>").next().unwrap())).unwrap())
        .collect()
}

/// The history list: each entry's id and kind.
fn listed(html: &str) -> Vec<(String, String)> {
    html.split("data-entry=\"")
        .skip(1)
        .map(|rest| {
            let id = rest.split('"').next().unwrap().to_string();
            (id, between(rest, "data-kind=\"", "\"").to_string())
        })
        .collect()
}

fn kept(fake: &Fake) -> Vec<(String, HistoryEntry)> {
    fake.history.lock().unwrap().clone()
}

fn entry(id: &str, kind: &str) -> (String, String) {
    (id.to_string(), kind.to_string())
}

#[test]
fn the_query_page_has_a_form_for_each_kind_and_each_carries_the_token() {
    let fake = indexed(3);
    let app = app(&fake);
    let response = app.handle(&authed("/query"));
    assert_eq!(response.status, 200);
    let html = response.body_text();
    assert_chrome(&html);
    assert!(html.contains("href=\"/query\" class=\"nav-current\""));
    for action in ["/query/find", "/query/aggregate", "/query/runCommand"] {
        let form = between(
            &html,
            &format!("method=\"post\" action=\"{action}\""),
            "</form>",
        );
        assert!(
            form.contains("name=\"admin_token\" value=\"test-token\""),
            "{action}"
        );
    }
    assert!(html.contains("<option value=\"shop\"></option>"));
    assert_eq!(
        initial(&html),
        serde_json::json!({"kind": "find", "form": {}})
    );
    // No results, no history yet.
    assert!(!html.contains("id=\"query-results\""));
    assert!(!html.contains("history-list"));
    // The page's script is a file, loaded before Alpine.
    let script = html
        .find("/static/js/query-page.js")
        .expect("the page's script");
    assert!(script < html.find("/static/js/alpine.min.js").unwrap());
    let asset = app.handle(&Request::get("/static/js/query-page.js"));
    assert_eq!(asset.status, 200);
    assert!(asset.body_text().contains("Alpine.data(\"queryPage\""));

    // The tab an address names; one it does not is the first.
    let tab = |url: &str| initial(&app.handle(&authed(url)).body_text())["kind"].clone();
    assert_eq!(tab("/query?kind=aggregate"), "aggregate");
    assert_eq!(tab("/query?kind=runCommand"), "runCommand");
    assert_eq!(tab("/query?kind=%3Cscript%3E"), "find");

    // Suggestions for the collection box.
    let names = app.handle(&authed("/query/_collections?db=shop"));
    assert_eq!(names.status, 200);
    assert_eq!(names.body_text(), "{\"collections\":[\"orders\"]}");
}

#[test]
fn a_find_shows_canonical_json_within_its_limit_and_is_remembered() {
    let fake = indexed(25);
    let app = app(&fake);
    let response = app.handle(&form(
        "/query/find",
        &[
            ("db", "shop"),
            ("coll", "orders"),
            ("filter", "{\"qty\": {\"$gt\": -1}}"),
            ("sort", "{\"_id\": -1}"),
            ("projection", ""),
            ("limit", "4"),
        ],
    ));
    assert_eq!(response.status, 200, "{}", response.body_text());
    let html = response.body_text();
    assert_chrome(&html);
    // One find, with the limit: the server closes the cursor at it.
    assert_eq!(
        fake.ran("find"),
        [
            doc! {"find": "orders", "filter": {"qty": {"$gt": -1}}, "limit": 4_i64,
            "sort": {"_id": -1}}
        ]
    );
    assert!(
        fake.cursors.lock().unwrap().is_empty(),
        "a cursor was left open"
    );
    let docs = results(&html);
    assert_eq!(docs.len(), 4);
    assert_eq!(
        docs[0],
        serde_json::json!({"_id": {"$numberInt": "25"}, "qty": {"$numberInt": "4"}})
    );
    assert!(html.contains("4 docs from <code>shop.orders</code> (the first 4: the limit)"));
    // The form comes back as it was typed, on its tab, without the token.
    assert_eq!(
        initial(&html),
        serde_json::json!({"kind": "find", "form": {
            "db": "shop", "coll": "orders", "filter": "{\"qty\": {\"$gt\": -1}}",
            "sort": "{\"_id\": -1}", "projection": "", "limit": "4"}})
    );
    assert!(!between(&html, "data-initial='", "'").contains("test-token"));

    // It is in the history, and a click's fetch gets its form back.
    assert_eq!(listed(&html), [entry("h1", "find")]);
    assert!(html.contains("<span class=\"history-summary\">2026-12-20 16:36:36 UTC</span>"));
    assert!(html.contains("shop.orders {&quot;qty&quot;: {&quot;$gt&quot;: -1}}"));
    let fetched = app.handle(&authed("/query/history/h1"));
    assert_eq!(fetched.status, 200);
    let fetched: serde_json::Value = serde_json::from_str(&fetched.body_text()).unwrap();
    assert_eq!(
        fetched,
        serde_json::json!({"db": "shop", "coll": "orders",
            "filter": "{\"qty\": {\"$gt\": -1}}", "sort": "{\"_id\": -1}", "projection": "",
            "limit": "4"})
    );
    let missing = app.handle(&authed("/query/history/h9"));
    assert_eq!(missing.status, 404);
    assert_eq!(
        missing.body_text(),
        "{\"detail\":\"history entry not found\"}"
    );

    // Limits: 50 when none is given, never more than 200, never fewer than 1.
    for (typed, sent) in [("", 50_i64), ("5000", 200), ("0", 1)] {
        app.handle(&form(
            "/query/find",
            &[("db", "shop"), ("coll", "orders"), ("limit", typed)],
        ));
        assert_eq!(
            fake.ran("find").last().unwrap().get_i64("limit"),
            Ok(sent),
            "{typed:?}"
        );
        assert!(fake.cursors.lock().unwrap().is_empty());
    }
    // Nothing matched is said, not left blank.
    let none = app.handle(&form(
        "/query/find",
        &[
            ("db", "shop"),
            ("coll", "orders"),
            ("filter", "{\"qty\": 99}"),
        ],
    ));
    assert!(none.body_text().contains("No documents matched."));
    assert!(none.body_text().contains("0 docs from"));
}

#[test]
fn a_query_that_is_mistyped_or_refused_says_so_and_is_not_remembered() {
    let fake = indexed(3);
    let app = app(&fake);
    let on = [("db", "shop"), ("coll", "orders")];
    let with = |more: &[(&'static str, &'static str)]| [&on[..], more].concat();
    for (url, fields, said) in [
        (
            "/query/find",
            vec![],
            vec!["Database is required.", "Collection is required."],
        ),
        (
            "/query/find",
            with(&[("filter", "[1]"), ("limit", "x")]),
            vec![
                "Filter must be a JSON object.",
                "Limit must be a whole number.",
            ],
        ),
        (
            "/query/find",
            with(&[("sort", "{a"), ("projection", "1")]),
            vec![
                "Sort is not valid Extended JSON: ",
                "Projection must be a JSON object.",
            ],
        ),
        ("/query/aggregate", with(&[]), vec!["Pipeline is required."]),
        (
            "/query/aggregate",
            with(&[("pipeline", "{}")]),
            vec!["Pipeline must be a JSON array."],
        ),
        (
            "/query/aggregate",
            with(&[("pipeline", "[{}, 3]")]),
            vec!["Pipeline stage 1 must be a JSON object."],
        ),
        (
            "/query/runCommand",
            vec![],
            vec!["Database is required.", "Command is required."],
        ),
        (
            "/query/runCommand",
            vec![("db", "shop"), ("command", "[]")],
            vec!["Command must be a JSON object."],
        ),
        (
            "/query/runCommand",
            vec![("db", "shop"), ("command", "{}")],
            vec!["Command must name a command."],
        ),
    ] {
        let response = app.handle(&form(url, &fields));
        assert_eq!(response.status, 400, "{url} {fields:?}");
        let html = response.body_text();
        assert_chrome(&html);
        for message in said {
            assert!(
                html.contains(&format!("<div class=\"error\">{message}")),
                "{url} {fields:?}: no {message}"
            );
        }
        assert!(!html.contains("id=\"query-results\""));
        // On the tab it was sent from.
        assert_eq!(initial(&html)["kind"], url.rsplit('/').next().unwrap());
    }
    assert!(fake
        .seen
        .lock()
        .unwrap()
        .iter()
        .all(|(name, _)| name == "listDatabases"));

    // The server's refusal, in its words, with a 400.
    let refused = app.handle(&form(
        "/query/aggregate",
        &with(&[("pipeline", "[{\"$<b>\": 1}]")]),
    ));
    assert_eq!(refused.status, 400);
    assert!(refused.body_text().contains(
        "<div class=\"error\">Unrecognized pipeline stage name: &#x27;$&lt;b&gt;&#x27;</div>"
    ));
    fake.fault("find", Fault::Refuse("the find was refused"));
    let refused = app.handle(&form("/query/find", &on));
    assert_eq!(refused.status, 400);
    assert!(refused
        .body_text()
        .contains("<div class=\"error\">the find was refused</div>"));
    assert!(kept(&fake).is_empty(), "a failed query was remembered");
}

#[test]
fn an_aggregate_stops_at_its_limit_and_leaves_no_cursor_open() {
    let fake = indexed(25);
    let app = app(&fake);
    let run = |pipeline: &str, limit: &str| {
        app.handle(&form(
            "/query/aggregate",
            &[
                ("db", "shop"),
                ("coll", "orders"),
                ("pipeline", pipeline),
                ("limit", limit),
            ],
        ))
    };
    // More to give than the page shows: read to the limit, then killed.
    let response = run("[{\"$match\": {\"qty\": {\"$gt\": -1}}}]", "4");
    assert_eq!(response.status, 200, "{}", response.body_text());
    let html = response.body_text();
    assert_eq!(results(&html).len(), 4);
    assert!(html.contains("(the first 4: the limit)"));
    // The pipeline as typed: nothing added to it.
    assert_eq!(
        fake.ran("aggregate"),
        [
            doc! {"aggregate": "orders", "pipeline": [{"$match": {"qty": {"$gt": -1}}}],
            "cursor": {}}
        ]
    );
    assert_eq!(fake.ran("getMore").len(), 1);
    let kills = fake.ran("killCursors");
    assert_eq!(kills.len(), 1);
    assert_eq!(kills[0].get_str("killCursors"), Ok("orders"));
    assert_eq!(kills[0].get_array("cursors").unwrap().len(), 1);
    assert!(
        fake.cursors.lock().unwrap().is_empty(),
        "a cursor was left open"
    );

    // A result that ends within the limit is read to its end: no kill.
    let response = run("[{\"$match\": {\"qty\": 3}}]", "");
    let html = response.body_text();
    assert_eq!(results(&html).len(), 4);
    assert!(!html.contains("the limit)"));
    assert_eq!(fake.ran("killCursors").len(), 1);
    assert!(fake.cursors.lock().unwrap().is_empty());

    // A getMore that fails: the error is said, and the cursor still goes.
    fake.fault("getMore", Fault::Refuse("the getMore was refused"));
    let response = run("[]", "10");
    assert_eq!(response.status, 400);
    assert!(response.body_text().contains("the getMore was refused"));
    assert_eq!(fake.ran("killCursors").len(), 2);
    assert!(fake.cursors.lock().unwrap().is_empty());

    assert_eq!(
        listed(&app.handle(&authed("/query")).body_text()),
        [entry("h2", "aggregate"), entry("h1", "aggregate")]
    );
}

#[test]
fn run_command_shows_the_reply_whatever_it_says() {
    let fake = indexed(25);
    let app = app(&fake);
    let run = |db: &str, command: &str| {
        app.handle(&form(
            "/query/runCommand",
            &[("db", db), ("command", command)],
        ))
    };
    let response = run("admin", "{\"ping\": 1}");
    assert_eq!(response.status, 200, "{}", response.body_text());
    let html = response.body_text();
    assert_eq!(
        results(&html),
        [serde_json::json!({"ok": {"$numberDouble": "1.0"}})]
    );
    assert!(html.contains("1 doc from <code>admin</code>"));
    assert_eq!(fake.ran("ping").last().unwrap(), &doc! {"ping": 1});
    assert_eq!(initial(&html)["kind"], "runCommand");

    // A refusal is a reply too: its message as the error, and all of it.
    let unknown = run("shop", "{\"frobnicate\": \"<x>\"}");
    assert_eq!(unknown.status, 400);
    let html = unknown.body_text();
    assert!(html.contains("<div class=\"error\">no such command: &#x27;frobnicate&#x27;</div>"));
    assert_eq!(results(&html)[0]["codeName"], "CommandNotFound");
    assert_eq!(
        results(&html)[0]["code"],
        serde_json::json!({"$numberInt": "59"})
    );

    // A cursor the operator opened is theirs: said, not killed.
    let opened = run("shop", "{\"find\": \"orders\"}");
    let html = opened.body_text();
    let id = results(&html)[0]["cursor"]["id"]["$numberLong"]
        .as_str()
        .unwrap()
        .to_string();
    assert_ne!(id, "0");
    assert!(html.contains(&format!(
        "<div class=\"notice\">This reply left cursor {id} open on the server."
    )));
    assert!(fake.ran("killCursors").is_empty());
    // ... and they can read on, or kill it, from the same box.
    let killed = run(
        "shop",
        &format!("{{\"killCursors\": \"orders\", \"cursors\": [{{\"$numberLong\": \"{id}\"}}]}}"),
    );
    assert_eq!(killed.status, 200);
    assert!(fake.cursors.lock().unwrap().is_empty());

    // A shutdown is answered, and the page says what it means.
    let shutdown = run("admin", "{\"shutdown\": 1}");
    assert_eq!(shutdown.status, 200);
    assert!(shutdown.body_text().contains(
        "<div class=\"notice\">The server accepted the shutdown: it is stopping. This \
         console goes on running, and its pages answer again once a server is back at that \
         address.</div>"
    ));

    // No reply at all is the error page, not a blank result.
    fake.fault("ping", Fault::Unreachable("the server is gone"));
    let gone = run("admin", "{\"ping\": 1}");
    assert_eq!(gone.status, 500);
    assert!(gone.body_text().contains("the server is gone"));
    // What succeeded is remembered; what was refused is not.
    let payloads: Vec<String> = kept(&fake).iter().map(|(_, e)| e.payload.clone()).collect();
    assert_eq!(payloads.len(), 4, "{payloads:?}");
    assert!(!payloads.iter().any(|p| p.contains("frobnicate")));
}

const SECRETS: [&str; 5] = [
    "hunter2-secret",
    "another-secret",
    "third-secret",
    "fourth-secret",
    "test-token",
];

#[test]
fn a_credential_or_the_token_is_never_kept_in_the_history() {
    let fake = indexed(3);
    let app = app(&fake);
    let run = |db: &str, command: &str| {
        let response = app.handle(&form(
            "/query/runCommand",
            &[("db", db), ("command", command)],
        ));
        assert_eq!(response.status, 200, "{}", response.body_text());
        response.body_text()
    };
    let created = run(
        "admin",
        "{\"createUser\": \"ann\", \"pwd\": \"hunter2-secret\", \
         \"roles\": [{\"role\": \"read\", \"db\": \"shop\"}]}",
    );
    // The server was sent what was typed.
    assert_eq!(
        fake.ran("createUser")[0].get_str("pwd"),
        Ok("hunter2-secret")
    );
    run(
        "admin",
        "{\"updateUser\": \"ann\", \"pwd\": \"another-secret\"}",
    );
    run(
        "shop",
        "{\"ping\": 1, \"comment\": {\"password\": \"third-secret\", \"t\": \"test-token\"}}",
    );
    app.handle(&form(
        "/query/find",
        &[
            ("db", "shop"),
            ("coll", "orders"),
            ("filter", "{\"apiKey\": \"fourth-secret\", \"qty\": 1}"),
        ],
    ));

    let all = kept(&fake);
    assert_eq!(all.len(), 4);
    for (_, entry) in &all {
        for secret in SECRETS {
            assert!(
                !entry.payload.contains(secret),
                "{secret} kept in {}",
                entry.payload
            );
        }
        assert!(entry.payload.contains("<redacted>"), "{}", entry.payload);
    }
    // What it was is still there: the command, the user, the roles.
    let form: serde_json::Value = serde_json::from_str(&all[0].1.payload).unwrap();
    assert_eq!(form["db"], "admin");
    let command: serde_json::Value =
        serde_json::from_str(form["command"].as_str().unwrap()).unwrap();
    assert_eq!(
        command,
        serde_json::json!({"createUser": "ann", "pwd": "<redacted>",
            "roles": [{"role": "read", "db": "shop"}]})
    );
    // Nor is it on the page's list, or in what a click fetches.
    let list = created
        .split("class=\"history-list\"")
        .nth(1)
        .expect("the history list");
    assert!(!list.contains("hunter2-secret"), "{list}");
    assert!(list.contains("&lt;redacted&gt;"));
    let ids = listed(&app.handle(&authed("/query")).body_text());
    assert_eq!(ids.len(), 4);
    for (id, _) in ids {
        let fetched = app
            .handle(&authed(&format!("/query/history/{id}")))
            .body_text();
        for secret in SECRETS {
            assert!(!fetched.contains(secret), "{secret} in {fetched}");
        }
    }
}

#[test]
fn a_history_is_its_users_own() {
    let fake = shop_and_hr();
    let app = app(&fake);
    let root = log_in(&app, "root", "root-pw");
    let reader = log_in(&app, "reader", "reader-pw");
    let as_user = |id: &str, request: Request| {
        app.handle(&request.with_header("Cookie", &format!("{TOKEN_COOKIE}; {SESSION}={id}")))
    };
    let find = |id: &str, db: &str, coll: &str| {
        as_user(id, form("/query/find", &[("db", db), ("coll", coll)]))
    };
    assert_eq!(find(&root, "hr", "people").status, 200);
    // `reader` reads `shop`, as itself: a query is the user's own command.
    let mine = find(&reader, "shop", "orders");
    assert_eq!(mine.status, 200, "{}", mine.body_text());
    assert_eq!(results(&mine.body_text()).len(), 3);
    assert!(mine.body_text().contains("as <code>reader</code>"));
    // ... and not `hr`: the server's refusal, with a 403, and no entry.
    let refused = find(&reader, "hr", "people");
    assert_eq!(refused.status, 403);
    assert!(refused
        .body_text()
        .contains("<div class=\"error\">not authorized on hr"));
    assert!(results(&refused.body_text()).is_empty());
    // A command `reader` may not run is refused the same way, reply shown.
    let command = as_user(
        &reader,
        form(
            "/query/runCommand",
            &[
                ("db", "shop"),
                ("command", "{\"createUser\": \"x\", \"pwd\": \"p\"}"),
            ],
        ),
    );
    assert_eq!(command.status, 403);
    assert_eq!(results(&command.body_text())[0]["codeName"], "Unauthorized");

    let owners: Vec<String> = kept(&fake).iter().map(|(owner, _)| owner.clone()).collect();
    assert_eq!(owners, ["root@admin", "reader@admin"]);
    // Each sees its own, and cannot fetch the other's by its id.
    let list = |id: &str| listed(&as_user(id, Request::get("/query")).body_text());
    assert_eq!(list(&root), [entry("h1", "find")]);
    assert_eq!(list(&reader), [entry("h2", "find")]);
    let fetch = |id: &str, entry: &str| {
        as_user(id, Request::get(&format!("/query/history/{entry}"))).status
    };
    assert_eq!(fetch(&reader, "h2"), 200);
    assert_eq!(fetch(&reader, "h1"), 404);
    assert_eq!(fetch(&root, "h2"), 404);
    // Without a session there is no history to read at all.
    let nobody = app.handle(&authed("/query/history/h1"));
    assert_eq!(nobody.status, 303);
    assert_eq!(nobody.header("Location"), Some("/login"));
}

#[test]
fn a_history_that_cannot_be_kept_is_said_and_the_query_is_still_answered() {
    let fake = indexed(3);
    let app = app(&fake);
    *fake.history_down.lock().unwrap() = true;
    let response = app.handle(&form("/query/find", &[("db", "shop"), ("coll", "orders")]));
    assert_eq!(response.status, 200);
    let html = response.body_text();
    assert_eq!(results(&html).len(), 3);
    assert!(html.contains(
        "<div class=\"error\">This query was not added to the history: the history&#x27;s \
         store is &lt;down&gt;</div>"
    ));
    assert!(html.contains(
        "<div class=\"error\">The query history could not be read: the history&#x27;s store \
         is &lt;down&gt;</div>"
    ));
    let fetched = app.handle(&authed("/query/history/h1"));
    assert_eq!(fetched.status, 500);
    assert!(fetched.body_text().contains("could not be read"));

    // A submission too long to keep fifty of is run, and not remembered.
    *fake.history_down.lock().unwrap() = false;
    let long = format!(
        "{{\"qty\": {{\"$gt\": -1}}, \"pad\": \"{}\"}}",
        "x".repeat(300_000)
    );
    let response = app.handle(&form(
        "/query/find",
        &[("db", "shop"), ("coll", "orders"), ("filter", &long)],
    ));
    assert_eq!(response.status, 200);
    assert!(response.body_text().contains(
        "<div class=\"error\">This query was not added to the history: it is longer than 256 \
         KiB.</div>"
    ));
    assert!(kept(&fake).is_empty());
}

#[test]
fn a_command_that_takes_long_does_not_stop_the_rest_of_the_console() {
    let fake = indexed(3);
    let app = Arc::new(app(&fake));
    let slow = {
        let app = app.clone();
        std::thread::spawn(move || {
            app.handle(&form(
                "/query/runCommand",
                &[("db", "admin"), ("command", "{\"hold\": 1}")],
            ))
        })
    };
    // The command is running, and holds its connection's turn.
    {
        let (state, changed) = &fake.hold;
        let mut state = state.lock().unwrap();
        while !state.0 {
            state = changed.wait(state).unwrap();
        }
    }
    // Meanwhile every other page answers, and so does another query.
    for url in [
        "/",
        "/db",
        "/db/shop/orders",
        "/query",
        "/db/shop/orders/indexes",
    ] {
        assert_eq!(app.handle(&authed(url)).status, 200, "{url}");
    }
    let other = app.handle(&form("/query/find", &[("db", "shop"), ("coll", "orders")]));
    assert_eq!(other.status, 200);
    assert_eq!(results(&other.body_text()).len(), 3);
    assert!(!slow.is_finished());
    {
        let (state, changed) = &fake.hold;
        state.lock().unwrap().1 = true;
        changed.notify_all();
    }
    let response = slow.join().unwrap();
    assert_eq!(response.status, 200);
    assert_eq!(results(&response.body_text())[0]["held"], true);
    // On a server without access control each write has a connection of
    // its own, so the shared one was never the slow command's.
    assert!(*fake.connections.lock().unwrap() >= 3);
}

#[test]
fn hostile_text_on_the_index_explain_and_query_pages_is_escaped() {
    let markup = "<img src=x onerror=alert(1)>";
    let fake = Fake::with(&[(
        HOSTILE_DB,
        HOSTILE_COLL,
        vec![doc! {"_id": markup, "v": "</pre><script>alert(2)</script>"}],
    )]);
    let app = app(&fake);
    let enc = |text: &str| {
        percent_encoding::utf8_percent_encode(text, percent_encoding::NON_ALPHANUMERIC).to_string()
    };
    let base = format!("/db/{}/{}", enc(HOSTILE_DB), enc(HOSTILE_COLL));
    let created = app.handle(&htmx(
        "POST",
        &format!("{base}/indexes"),
        &[("key", "{\"<b>k</b>\": 1}"), ("name", markup)],
    ));
    assert_eq!(created.status, 200, "{}", created.body_text());
    let typed = "</textarea><script>alert(3)</script>";
    for url in [
        format!("{base}/indexes"),
        format!("{base}/indexes/_rows"),
        format!("{base}/indexes/{}/drop-confirm", enc(markup)),
        format!(
            "{base}/explain?filter={}",
            enc(&format!("{{\"<b>f</b>\": \"{typed}\"}}"))
        ),
        format!("{base}/explain?filter={}&hint={}", enc(typed), enc(typed)),
    ] {
        let response = app.handle(&authed(&url));
        assert!(
            response.status == 200 || response.status == 400,
            "{url}: {}",
            response.status
        );
        let html = response.body_text();
        assert_no_markup_from_names(&html);
        for raw in [
            "<b>k</b>",
            "<b>f</b>",
            "<script>alert(3)",
            "</textarea><script>",
        ] {
            assert!(!html.contains(raw), "{raw} reached {url} unescaped");
        }
    }
    let find = [("db", HOSTILE_DB), ("coll", HOSTILE_COLL)];
    for (url, fields) in [
        (
            "/query/find",
            [&find[..], &[("filter", "{\"v\": {\"$gt\": \"\"}}")]].concat(),
        ),
        ("/query/find", [&find[..], &[("filter", typed)]].concat()),
        (
            "/query/aggregate",
            [&find[..], &[("pipeline", "[]")]].concat(),
        ),
        (
            "/query/runCommand",
            vec![
                ("db", HOSTILE_DB),
                (
                    "command",
                    "{\"<script>alert(3)</script>\": \"\\\"><script>alert(3)</script>\"}",
                ),
            ],
        ),
    ] {
        let html = app.handle(&form(url, &fields)).body_text();
        assert_chrome(&html);
        assert_no_markup_from_names(&html);
        for raw in [
            "<script>alert(2)",
            "<script>alert(3)",
            "</pre><script>",
            "</textarea><script>",
        ] {
            assert!(!html.contains(raw), "{raw} reached {url} unescaped");
        }
    }
    // The history list holds the same text, escaped, and an entry's id and
    // kind are attributes the script reads, not script.
    let page = app.handle(&authed("/query")).body_text();
    assert_no_markup_from_names(&page);
    assert!(!page.contains("<script>alert("));
    assert_eq!(listed(&page).len(), 2);
    assert!(page.contains("@click=\"loadHistory($el.dataset.entry, $el.dataset.kind)\""));
}

// ------------------------------------------------------------ live feeds --

/// The feed `request` is answered with; a whole reply is a failure.
fn feed_of(app: &App, request: &Request) -> Box<dyn Feed> {
    match app.answer(request) {
        Answer::Stream(head, feed) => {
            assert_eq!(head.status, 200);
            assert_eq!(head.content_type, "text/event-stream");
            assert_eq!(head.header("Cache-Control"), Some("no-store"));
            assert_eq!(head.header("X-Content-Type-Options"), Some("nosniff"));
            feed
        }
        Answer::Whole(reply) => panic!("no feed: {} {}", reply.status, reply.body_text()),
    }
}

/// The whole reply `request` is answered with; a feed is a failure.
fn no_feed(app: &App, request: &Request) -> Response {
    match app.answer(request) {
        Answer::Whole(reply) => reply,
        Answer::Stream(..) => panic!("a feed was opened for {}", request.path),
    }
}

/// Step `feed` until it gives events (`Some`) or ends (`None`). No step may
/// wait long: the listener looks at its stop flag between two.
fn events_of(feed: &mut dyn Feed) -> Option<Vec<Event>> {
    let until = Instant::now() + Duration::from_secs(5);
    loop {
        let began = Instant::now();
        let step = feed.step();
        assert!(
            began.elapsed() < Duration::from_millis(1000),
            "a step took {:?}",
            began.elapsed()
        );
        match step {
            Step::Events(events) => return Some(events),
            Step::End => return None,
            Step::Idle => assert!(Instant::now() < until, "the feed gave nothing in 5 s"),
        }
    }
}

fn names(events: &[Event]) -> Vec<&'static str> {
    events.iter().map(|event| event.name).collect()
}

fn data(event: &Event) -> serde_json::Value {
    serde_json::from_str(&event.data).unwrap_or_else(|e| panic!("{e}: {}", event.data))
}

fn wait_until(what: &str, done: impl Fn() -> bool) {
    let until = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < until, "{what}: not within 10 s");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// A change event as a server sends one, with markup in what it carries.
fn change(n: i32) -> Document {
    doc! {
        "_id": {"_data": format!("82{n:06}")},
        "operationType": "insert",
        "ns": {"db": "shop", "coll": "orders"},
        "documentKey": {"_id": n},
        "fullDocument": {"_id": n, "big": 5_000_000_000_i64,
                         "note": "</script><script>alert(1)</script>\nsecond line"},
    }
}

fn watched(fake: &Fake) -> usize {
    fake.watching.lock().unwrap().len()
}

#[test]
fn the_change_stream_page_puts_the_address_back_in_its_controls() {
    let fake = Fake::with(&[]);
    let app = app(&fake);
    // The sidebar's link: nothing is watched until Watch is pressed.
    let html = app.handle(&authed("/changestream")).body_text();
    assert_chrome(&html);
    assert!(html.contains("<h1>Change stream</h1>"));
    assert!(html.contains("class=\"nav-current\">Change stream</a>"));
    assert_eq!(
        initial(&html),
        serde_json::json!({
            "scope": "cluster", "watch": false, "db": "", "coll": "",
            "fullDocument": "default", "fullDocumentBeforeChange": "off",
            "resumeAfter": "", "startAfter": "", "startAtOperationTime": "", "pipeline": "",
        })
    );
    // Server-Sent Events, and no socket of the Python console's.
    assert!(html.contains("new EventSource(`/events/changes/${this.scope}"));
    assert!(!html.contains("WebSocket") && !html.contains("/ws/"));
    // The page itself asks the server nothing.
    assert!(fake.ran("aggregate").is_empty());

    let html = app
        .handle(&authed(
            "/changestream?scope=coll&db=shop&coll=orders&fullDocument=updateLookup\
             &resumeAfter=%7B%22_data%22%3A%22AB%22%7D&pipeline=%5B%5D",
        ))
        .body_text();
    let said = initial(&html);
    assert_eq!(said["scope"], "coll");
    assert_eq!(said["watch"], true);
    assert_eq!(said["db"], "shop");
    assert_eq!(said["coll"], "orders");
    assert_eq!(said["fullDocument"], "updateLookup");
    assert_eq!(said["resumeAfter"], "{\"_data\":\"AB\"}");
    assert_eq!(said["pipeline"], "[]");

    // What the address says is data in the page, whatever it says.
    let hostile = app
        .handle(&authed(
            "/changestream?scope=db&db=%27%3E%3C%2Fscript%3E%3Cscript%3Ealert(1)%3C%2Fscript%3E",
        ))
        .body_text();
    assert!(!hostile.contains("<script>alert(1)"), "{hostile}");
    assert!(!hostile.contains("'></script>"));
    assert_eq!(
        initial(&hostile)["db"],
        "'></script><script>alert(1)</script>"
    );
}

#[test]
fn the_metrics_feed_sends_a_sample_at_once_and_then_one_a_second() {
    let fake = Fake::with(&[]);
    let app = app(&fake);
    let began = Instant::now();
    let mut feed = feed_of(&app, &authed("/events/metrics"));
    assert_eq!(app.streams(), 1);
    let first = events_of(feed.as_mut()).unwrap();
    assert!(
        began.elapsed() < Duration::from_millis(500),
        "the first sample waited"
    );
    assert_eq!(names(&first), ["tick"]);
    let sample = data(&first[0]);
    // The figures of serverStatus, as the dashboard's tiles read them.
    assert_eq!(sample["uptime"], 185);
    assert_eq!(
        sample["connections"],
        serde_json::json!({"current": 3, "totalCreated": 17})
    );
    assert_eq!(
        sample["opcounters"],
        serde_json::json!({"insert": 5, "query": 6, "update": 7, "delete": 8, "getmore": 9,
                           "command": 10})
    );
    assert_eq!(sample["requests"], 1234);
    assert!(sample["ts"].as_f64().unwrap() > 1.7e9);
    // A rate needs two samples: none yet.
    assert_eq!(sample["delta"]["insert"], 0);
    assert_eq!(sample["delta"]["requests"], 0);

    let second = events_of(feed.as_mut()).unwrap();
    let waited = began.elapsed();
    assert!(
        waited > Duration::from_millis(700) && waited < Duration::from_millis(2500),
        "the second sample came after {waited:?}"
    );
    assert_eq!(names(&second), ["tick"]);
    assert_eq!(fake.ran("serverStatus").len(), 2);
    // The feed has a connection of its own: not the one the pages share.
    assert_eq!(*fake.connections.lock().unwrap(), 2);
    drop(feed);
    assert_eq!(app.streams(), 0);
}

#[test]
fn a_change_stream_feed_says_what_it_watches_then_each_change_and_kills_its_cursor() {
    let fake = Fake::with(&[("shop", "orders", numbered(1))]);
    let app = app(&fake);
    let mut feed = feed_of(
        &app,
        &authed("/events/changes/coll?db=shop&coll=orders&fullDocument=updateLookup"),
    );
    let opened = events_of(feed.as_mut()).unwrap();
    assert_eq!(names(&opened), ["watching"]);
    assert_eq!(
        data(&opened[0]),
        serde_json::json!({"scope": "coll", "namespace": "shop.orders",
                           "options": ["fullDocument"]})
    );
    assert_eq!(
        fake.ran("aggregate"),
        [doc! {"aggregate": "orders",
        "pipeline": [{"$changeStream": {"fullDocument": "updateLookup"}}], "cursor": {},
        "comment": FEED_COMMENT}]
    );
    assert_eq!(watched(&fake), 1);
    let cursor = fake.watching.lock().unwrap()[0];

    fake.changes.lock().unwrap().extend([change(1), change(2)]);
    let changes = events_of(feed.as_mut()).unwrap();
    assert_eq!(names(&changes), ["change", "change"]);
    // Canonical Extended JSON: every value names its type.
    let first = data(&changes[0]);
    assert_eq!(first["operationType"], "insert");
    assert_eq!(
        first["documentKey"]["_id"],
        serde_json::json!({"$numberInt": "1"})
    );
    assert_eq!(
        first["fullDocument"]["big"],
        serde_json::json!({"$numberLong": "5000000000"})
    );
    assert_eq!(first["_id"], serde_json::json!({"_data": "82000001"}));
    // Text in a document is text in the JSON: its line break is an escape,
    // so it cannot end the event's data.
    assert_eq!(
        first["fullDocument"]["note"],
        "</script><script>alert(1)</script>\nsecond line"
    );
    assert!(changes[0].data.contains("\\nsecond line"));

    // Each wait for more is one step long, on the feed's cursor.
    let more = fake.ran("getMore");
    assert!(!more.is_empty());
    for one in &more {
        assert_eq!(
            one,
            &doc! {"getMore": cursor, "collection": "orders", "batchSize": 101, "maxTimeMS": 100}
        );
    }
    assert!(fake.ran("killCursors").is_empty());
    drop(feed);
    assert_eq!(
        fake.ran("killCursors"),
        [doc! {"killCursors": "orders", "cursors": [cursor]}]
    );
    assert_eq!(watched(&fake), 0);
    assert_eq!(app.streams(), 0);
}

#[test]
fn a_database_and_the_whole_server_are_watched_through_their_own_cursors() {
    let fake = Fake::with(&[("shop", "orders", numbered(1))]);
    let app = app(&fake);
    let mut db = feed_of(&app, &authed("/events/changes/db?db=shop"));
    assert_eq!(
        data(&events_of(db.as_mut()).unwrap()[0]),
        serde_json::json!({"scope": "db", "namespace": "shop", "options": []})
    );
    let mut cluster = feed_of(&app, &authed("/events/changes/cluster"));
    assert_eq!(
        data(&events_of(cluster.as_mut()).unwrap()[0])["namespace"],
        "<cluster>"
    );
    assert_eq!(
        fake.ran("aggregate"),
        [
            doc! {"aggregate": 1, "pipeline": [{"$changeStream": {}}], "cursor": {},
            "comment": FEED_COMMENT},
            doc! {"aggregate": 1,
            "pipeline": [{"$changeStream": {"allChangesForCluster": true}}], "cursor": {},
            "comment": FEED_COMMENT},
        ]
    );
    assert_eq!(db.step(), Step::Idle);
    drop(db);
    drop(cluster);
    // What `getMore` and `killCursors` are told such a cursor is on.
    for kill in fake.ran("killCursors") {
        assert_eq!(kill.get_str("killCursors"), Ok("$cmd.aggregate"));
    }
    assert_eq!(fake.ran("killCursors").len(), 2);
    assert_eq!(watched(&fake), 0);
}

#[test]
fn a_feed_that_is_refused_or_mistyped_says_why_and_ends() {
    let fake = Fake::with(&[("shop", "orders", numbered(1))]);
    let app = app(&fake);
    // The server refuses the stream: its words, and no cursor.
    fake.fault("aggregate", Fault::Refuse("the <server> says no"));
    let mut feed = feed_of(&app, &authed("/events/changes/db?db=shop"));
    let said = events_of(feed.as_mut()).unwrap();
    assert_eq!(names(&said), ["failed"]);
    assert_eq!(
        data(&said[0]),
        serde_json::json!({"message": "the <server> says no"})
    );
    assert_eq!(events_of(feed.as_mut()), None);
    drop(feed);
    assert!(fake.ran("killCursors").is_empty());
    fake.faults.lock().unwrap().clear();

    // An option that cannot be read: said, and the server is not asked.
    let before = fake.ran("aggregate").len();
    let mut feed = feed_of(
        &app,
        &authed("/events/changes/db?db=shop&resumeAfter=%3Cnope%3E"),
    );
    let said = events_of(feed.as_mut()).unwrap();
    assert_eq!(names(&said), ["failed"]);
    assert!(data(&said[0])["message"]
        .as_str()
        .unwrap()
        .starts_with("resumeAfter is not valid Extended JSON"));
    assert_eq!(events_of(feed.as_mut()), None);
    assert_eq!(fake.ran("aggregate").len(), before);
    drop(feed);

    // No reply at all is said too, not a stream that never speaks.
    fake.fault("serverStatus", Fault::Unreachable("the server is <gone>"));
    let mut feed = feed_of(&app, &authed("/events/metrics"));
    let said = events_of(feed.as_mut()).unwrap();
    assert_eq!(names(&said), ["failed"]);
    assert!(data(&said[0])["message"]
        .as_str()
        .unwrap()
        .contains("the server is <gone>"));
    assert_eq!(events_of(feed.as_mut()), None);
    drop(feed);
    fake.faults.lock().unwrap().clear();

    // A `getMore` the server refuses ends the feed, and the cursor is
    // still asked to be killed.
    let mut feed = feed_of(&app, &authed("/events/changes/db?db=shop"));
    assert_eq!(names(&events_of(feed.as_mut()).unwrap()), ["watching"]);
    fake.fault("getMore", Fault::Refuse("the cursor is <lost>"));
    let said = events_of(feed.as_mut()).unwrap();
    assert_eq!(
        data(&said[0]),
        serde_json::json!({"message": "the cursor is <lost>"})
    );
    assert_eq!(events_of(feed.as_mut()), None);
    drop(feed);
    assert_eq!(fake.ran("killCursors").len(), 1);
    assert_eq!(app.streams(), 0);
}

#[test]
fn a_stream_the_server_closes_is_said_to_have_ended() {
    let fake = Fake::with(&[("shop", "orders", numbered(1))]);
    let app = app(&fake);
    let mut feed = feed_of(&app, &authed("/events/changes/coll?db=shop&coll=orders"));
    assert_eq!(names(&events_of(feed.as_mut()).unwrap()), ["watching"]);
    // As after the collection is dropped: the last events, and cursor 0.
    fake.changes.lock().unwrap().push(doc! {
        "_id": {"_data": "82FF"}, "operationType": "invalidate",
    });
    *fake.closing.lock().unwrap() = true;
    let last = events_of(feed.as_mut()).unwrap();
    assert_eq!(names(&last), ["change", "ended"]);
    assert_eq!(data(&last[0])["operationType"], "invalidate");
    assert_eq!(
        data(&last[1]),
        serde_json::json!({"reason": "The server closed the change stream."})
    );
    assert_eq!(events_of(feed.as_mut()), None);
    drop(feed);
    // There is no cursor left to kill.
    assert!(fake.ran("killCursors").is_empty());
}

#[test]
fn feeds_beyond_the_cap_are_refused_and_a_closed_one_makes_room() {
    let fake = Fake::with(&[]);
    let app = app(&fake);
    let mut open: Vec<Box<dyn Feed>> = (0..MOST_STREAMS)
        .map(|_| feed_of(&app, &authed("/events/metrics")))
        .collect();
    assert_eq!(app.streams(), MOST_STREAMS);
    let over = no_feed(&app, &authed("/events/metrics"));
    assert_eq!(over.status, 503);
    assert_eq!(over.header("Retry-After"), Some("5"));
    assert_eq!(
        over.body_text(),
        "the admin console is serving too many live feeds"
    );
    // The pages are served all the same.
    assert_eq!(app.handle(&authed("/")).status, 200);
    open.pop();
    assert_eq!(app.streams(), MOST_STREAMS - 1);
    open.push(feed_of(&app, &authed("/events/changes/cluster")));
    assert_eq!(no_feed(&app, &authed("/events/metrics")).status, 503);
    drop(open);
    assert_eq!(app.streams(), 0);

    // What is not a feed takes no place: no such feed, a scope without its
    // database, a HEAD, and a method a feed does not answer to.
    for (url, status) in [
        ("/events/nothing", 404),
        ("/events/changes/everything", 404),
        ("/events/changes/db", 400),
        ("/events/changes/coll?db=shop", 400),
    ] {
        let reply = no_feed(&app, &authed(url));
        assert_eq!(reply.status, status, "{url}");
        assert_eq!(reply.content_type, "text/plain; charset=utf-8");
    }
    let head = no_feed(
        &app,
        &Request::new("HEAD", "/events/metrics").with_header("X-Admin-Token", TOKEN),
    );
    assert_eq!(
        (head.status, head.content_type.as_str()),
        (200, "text/event-stream")
    );
    let post = no_feed(
        &app,
        &Request::post("/events/metrics", &[]).with_header("X-Admin-Token", TOKEN),
    );
    assert_eq!(
        (post.status, post.header("Allow")),
        (405, Some("GET, HEAD"))
    );
    assert_eq!(app.streams(), 0);
    // Without the token there is no feed, as there is no page.
    assert_eq!(no_feed(&app, &Request::get("/events/metrics")).status, 401);
    assert_eq!(
        no_feed(&app, &Request::get("/events/changes/cluster")).status,
        401
    );
}

#[test]
fn with_access_control_a_feed_needs_a_session_and_is_its_users_own() {
    let fake = shop_and_hr();
    let app = app(&fake);
    // The token alone opens no feed, and asks the server nothing.
    for url in [
        "/events/metrics",
        "/events/changes/coll?db=shop&coll=orders",
    ] {
        let reply = no_feed(&app, &Request::get(url).with_header("Cookie", TOKEN_COOKIE));
        assert_eq!(
            (reply.status, reply.header("Location")),
            (303, Some("/login")),
            "{url}"
        );
        let reply = no_feed(&app, &visit(url, "not-a-session"));
        assert_eq!(reply.status, 303, "{url}");
        assert_eq!(no_feed(&app, &Request::get(url)).status, 401);
    }
    assert!(fake.ran("aggregate").is_empty() && fake.ran("serverStatus").is_empty());
    assert_eq!(app.streams(), 0);

    // `reader` may read `shop`: that stream opens, as that user.
    let reader = log_in(&app, "reader", "reader-pw");
    let connections = *fake.connections.lock().unwrap();
    let mut shop = feed_of(
        &app,
        &visit("/events/changes/coll?db=shop&coll=orders", &reader),
    );
    assert_eq!(names(&events_of(shop.as_mut()).unwrap()), ["watching"]);
    // On a second connection of the same user, so that its waiting does not
    // take the turns of the session's pages.
    assert_eq!(*fake.connections.lock().unwrap(), connections + 1);
    assert_eq!(app.handle(&visit("/db/shop/orders", &reader)).status, 200);
    fake.changes.lock().unwrap().push(change(7));
    assert_eq!(names(&events_of(shop.as_mut()).unwrap()), ["change"]);

    // What `reader` may not see is refused by the server, in its words.
    for (url, refusal) in [
        (
            "/events/changes/coll?db=hr&coll=people",
            "not authorized on hr to execute command { aggregate: 1 }",
        ),
        (
            "/events/changes/cluster",
            "not authorized on admin to execute command { aggregate: 1 }",
        ),
        (
            "/events/metrics",
            "not authorized on admin to execute command { serverStatus: 1 }",
        ),
    ] {
        let mut feed = feed_of(&app, &visit(url, &reader));
        let said = events_of(feed.as_mut()).unwrap();
        assert_eq!(names(&said), ["failed"], "{url}");
        assert_eq!(
            data(&said[0]),
            serde_json::json!({"message": refusal}),
            "{url}"
        );
        assert_eq!(events_of(feed.as_mut()), None, "{url}");
    }
    assert_eq!(watched(&fake), 1);

    // `root` may see all of it.
    let root = log_in(&app, "root", "root-pw");
    let mut figures = feed_of(&app, &visit("/events/metrics", &root));
    assert_eq!(names(&events_of(figures.as_mut()).unwrap()), ["tick"]);
    let mut all = feed_of(&app, &visit("/events/changes/cluster", &root));
    assert_eq!(names(&events_of(all.as_mut()).unwrap()), ["watching"]);
    drop((shop, figures, all));
    assert_eq!(watched(&fake), 0);
    assert_eq!(app.streams(), 0);
}

#[test]
fn a_feed_ends_with_its_session() {
    let fake = shop_and_hr();
    let app = app(&fake);
    let id = log_in(&app, "root", "root-pw");
    let mut feed = feed_of(
        &app,
        &visit("/events/changes/coll?db=shop&coll=orders", &id),
    );
    assert_eq!(names(&events_of(feed.as_mut()).unwrap()), ["watching"]);
    let mut figures = feed_of(&app, &visit("/events/metrics", &id));
    assert_eq!(names(&events_of(figures.as_mut()).unwrap()), ["tick"]);
    // For as long as the session lasts the feed goes on.
    std::thread::sleep(Duration::from_millis(700));
    assert_eq!(feed.step(), Step::Idle);

    // Logged out: within a second each feed says so and is over.
    let out = app.handle(
        &Request::post("/logout", &[("admin_token", TOKEN)])
            .with_header("Cookie", &format!("{TOKEN_COOKIE}; {SESSION}={id}")),
    );
    assert_eq!(out.status, 303);
    let began = Instant::now();
    for feed in [feed.as_mut(), figures.as_mut()] {
        let last = events_of(feed).unwrap();
        assert_eq!(names(&last), ["ended"]);
        assert_eq!(
            data(&last[0]),
            serde_json::json!({"reason": "The session ended. Log in again to go on."})
        );
        assert_eq!(events_of(feed), None);
    }
    assert!(
        began.elapsed() < Duration::from_millis(1500),
        "{:?}",
        began.elapsed()
    );
    // Not one more command is run as the user who left, but the one that
    // lets go of the cursor.
    let ran = fake.seen.lock().unwrap().len();
    drop((feed, figures));
    assert_eq!(fake.seen.lock().unwrap().len(), ran + 1);
    assert_eq!(fake.ran("killCursors").len(), 1);
    assert_eq!(watched(&fake), 0);

    // A session that is idle ends, and its feed with it: a feed left open
    // in a tab is not what keeps a session alive.
    let idle = Duration::from_millis(600);
    let app = App::with_session_limits(TOKEN.to_string(), fake.clone(), idle, 4).unwrap();
    let id = log_in(&app, "root", "root-pw");
    let mut feed = feed_of(&app, &visit("/events/changes/cluster", &id));
    assert_eq!(names(&events_of(feed.as_mut()).unwrap()), ["watching"]);
    let began = Instant::now();
    assert_eq!(names(&events_of(feed.as_mut()).unwrap()), ["ended"]);
    assert!(
        began.elapsed() >= Duration::from_millis(400) && began.elapsed() < Duration::from_secs(3),
        "{:?}",
        began.elapsed()
    );
    drop(feed);
    assert_eq!(watched(&fake), 0);
    assert_eq!(app.streams(), 0);
    let late = app.handle(&visit("/db", &id));
    assert_eq!(
        (late.status, late.header("Location")),
        (303, Some("/login"))
    );
}

/// Ask for the feed at `url` on a new connection; the connection, and what
/// has been read of the reply so far (its head at least).
fn open_feed(address: std::net::SocketAddr, url: &str) -> (TcpStream, String) {
    let mut stream = TcpStream::connect(address).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_millis(100)))
        .unwrap();
    stream
        .write_all(
            format!("GET {url} HTTP/1.1\r\nHost: {address}\r\nX-Admin-Token: {TOKEN}\r\n\r\n")
                .as_bytes(),
        )
        .unwrap();
    let mut read = String::new();
    read_to(&mut stream, &mut read, "\r\n\r\n");
    (stream, read)
}

/// Read from `stream` into `read` until it holds `needle`; `false` if the
/// server closed the connection first.
fn read_on(stream: &mut TcpStream, read: &mut String, needle: &str) -> bool {
    let until = Instant::now() + Duration::from_secs(10);
    let mut chunk = [0u8; 4096];
    while !read.contains(needle) {
        assert!(
            Instant::now() < until,
            "no {needle:?} within 10 s in {read:?}"
        );
        match stream.read(&mut chunk) {
            Ok(0) => return false,
            Ok(n) => read.push_str(&String::from_utf8_lossy(&chunk[..n])),
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            // Reset by the server's close: closed all the same.
            Err(_) => return false,
        }
    }
    true
}

fn read_to(stream: &mut TcpStream, read: &mut String, needle: &str) {
    assert!(
        read_on(stream, read, needle),
        "closed before {needle:?}: {read:?}"
    );
}

fn serving(fake: &Arc<Fake>) -> AdminServer {
    AdminServer::start_with_token(&AdminOptions::default(), fake.clone(), TOKEN.to_string())
        .unwrap()
}

#[test]
fn the_listener_serves_a_feed_as_server_sent_events_until_the_client_leaves() {
    let fake = Fake::with(&[("shop", "orders", numbered(1))]);
    let mut server = serving(&fake);
    let address = server.address();
    let (mut stream, mut read) = open_feed(address, "/events/changes/coll?db=shop&coll=orders");
    let head = read.split("\r\n\r\n").next().unwrap().to_string();
    assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
    assert!(
        head.contains("\r\nContent-Type: text/event-stream\r\n"),
        "{head}"
    );
    assert!(head.contains("\r\nCache-Control: no-store\r\n"), "{head}");
    assert!(head.ends_with("\r\nConnection: close"), "{head}");
    // A stream has no length to state.
    assert!(
        !head.to_ascii_lowercase().contains("content-length"),
        "{head}"
    );
    read_to(&mut stream, &mut read, "\"scope\":\"coll\"");
    read_to(&mut stream, &mut read, "}\n\n");
    assert!(
        read.contains("\r\n\r\nretry: 2000\n\nevent: watching\ndata: {"),
        "{read}"
    );
    let said = read.split("event: watching\ndata: ").nth(1).unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(said.trim_end()).unwrap(),
        serde_json::json!({"scope": "coll", "namespace": "shop.orders", "options": []})
    );

    fake.changes.lock().unwrap().push(change(3));
    read_to(
        &mut stream,
        &mut read,
        "second line\"\ndata:   }\ndata: }\n\n",
    );
    let event = read.split("event: change\n").nth(1).unwrap();
    // Every line of the event's data is a `data:` line of the one event.
    let body: Vec<&str> = event.trim_end().split('\n').collect();
    assert!(
        body.iter().all(|line| line.starts_with("data: ")),
        "{event}"
    );
    let text: Vec<&str> = body.iter().map(|line| &line[6..]).collect();
    let sent: serde_json::Value = serde_json::from_str(&text.join("\n")).unwrap();
    assert_eq!(
        sent["documentKey"]["_id"],
        serde_json::json!({"$numberInt": "3"})
    );

    // The pages are served while the feed is open.
    assert_eq!(get(address, "/healthz", "").0, 200);
    assert_eq!(watched(&fake), 1);
    // The client leaves without a word: the cursor is killed.
    drop(stream);
    wait_until("the cursor of a client that left is killed", || {
        watched(&fake) == 0
    });
    assert_eq!(fake.ran("killCursors").len(), 1);

    // A feed that is over closes the connection.
    fake.fault("aggregate", Fault::Refuse("no"));
    let (mut stream, mut read) = open_feed(address, "/events/changes/cluster");
    read_to(
        &mut stream,
        &mut read,
        "event: failed\ndata: {\"message\":\"no\"}\n\n",
    );
    assert!(!read_on(&mut stream, &mut read, "never sent"));
    server.stop();
}

#[test]
fn stopping_the_console_ends_its_feeds_at_once() {
    let fake = Fake::with(&[("shop", "orders", numbered(1))]);
    let mut server = serving(&fake);
    let address = server.address();
    let mut open: Vec<(TcpStream, String)> = (0..4)
        .map(|_| open_feed(address, "/events/changes/db?db=shop"))
        .collect();
    open.push(open_feed(address, "/events/metrics"));
    for (stream, read) in &mut open[..4] {
        read_to(stream, read, "event: watching\n");
    }
    assert_eq!(watched(&fake), 4);
    let began = Instant::now();
    server.stop();
    let took = began.elapsed();
    assert!(took < Duration::from_millis(1500), "stop took {took:?}");
    // On return no thread of the console holds the server: every cursor is
    // killed already, and every client finds its stream closed.
    assert_eq!(watched(&fake), 0);
    assert_eq!(fake.ran("killCursors").len(), 4);
    for (stream, read) in &mut open {
        assert!(!read_on(stream, read, "never sent"));
    }
}

#[test]
fn a_quiet_feed_sends_a_comment_so_that_a_dead_client_is_found_out() {
    let fake = Fake::with(&[("shop", "orders", numbered(1))]);
    let mut server = serving(&fake);
    let (mut stream, mut read) = open_feed(server.address(), "/events/changes/db?db=shop");
    let began = Instant::now();
    read_to(&mut stream, &mut read, "\n\n: still here\n\n");
    let waited = began.elapsed();
    assert!(
        waited > Duration::from_secs(3) && waited < Duration::from_secs(8),
        "{waited:?}"
    );
    server.stop();
}

#[test]
fn a_client_that_does_not_read_is_dropped() {
    let fake = Fake::with(&[("shop", "orders", numbered(1))]);
    let mut server = serving(&fake);
    let address = server.address();
    // Events as fast as they can be had, a quarter of a megabyte each.
    *fake.flood.lock().unwrap() = true;
    let mut stream = TcpStream::connect(address).unwrap();
    stream
        .write_all(
            format!(
                "GET /events/changes/db?db=shop HTTP/1.1\r\nHost: {address}\r\n\
                 X-Admin-Token: {TOKEN}\r\n\r\n"
            )
            .as_bytes(),
        )
        .unwrap();
    wait_until("the stream is opened", || !fake.ran("aggregate").is_empty());
    // Nothing is read. The connection's buffers fill, a write waits its
    // five seconds, and the client is dropped: the feed's cursor is killed
    // and the events stop being fetched. Nothing was kept for it meanwhile:
    // an event is fetched only when the last was written.
    let until = Instant::now() + Duration::from_secs(40);
    while watched(&fake) != 0 {
        assert!(
            Instant::now() < until,
            "a client that reads nothing was never dropped"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    let fetched = fake.ran("getMore").len();
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(fake.ran("getMore").len(), fetched);
    // The console is none the worse.
    assert_eq!(get(address, "/healthz", "").0, 200);
    drop(stream);
    server.stop();
}

// ---- slice 6: operations ---------------------------------------------------

/// A fragment as htmx asks for it.
fn fragment(app: &App, url: &str) -> Response {
    app.handle(&authed(url).with_header("HX-Request", "true"))
}

fn at(html: &str, needle: &str) -> usize {
    html.find(needle)
        .unwrap_or_else(|| panic!("no {needle} in {html}"))
}

/// What `currentOp` lists: a client's operation, one of the console's own,
/// a connection that is running nothing (as mongod lists one), and a row
/// that is not an operation.
fn running() -> Vec<Document> {
    vec![
        doc! {"type": "op", "host": "fakehost:27018", "desc": "conn7", "connectionId": 7_i64,
        "client": "10.0.0.5:5555", "appName": "<b>app</b>", "active": true,
        "effectiveUsers": [{"user": "ann<i>", "db": "admin"}], "opid": 41_i64,
        "secs_running": 12_i64, "op": "command", "ns": "shop.orders",
        "command": {"find": "orders", "filter": {"hidden-filter": "<u>f</u>"}},
        "killPending": true},
        doc! {"type": "op", "desc": "conn9", "connectionId": 9_i64, "appName": APP_NAME,
        "active": true, "opid": 55_i64, "secs_running": 0_i64, "op": "command",
        "ns": "admin.$cmd", "command": {"currentOp": 1}},
        doc! {"type": "op", "desc": "conn3", "connectionId": 3_i64, "client": "10.0.0.6:1",
        "active": false},
        doc! {"type": "idleSession", "desc": "a-session"},
    ]
}

const OWN_OPERATION: &str = "title=\"One of the admin console's own connections\"";
const OWN_CURSOR: &str = "title=\"A change stream the admin console is showing\"";

#[test]
fn the_connections_page_lists_what_is_running_and_marks_the_consoles_own() {
    let fake = Fake::with(&[]);
    *fake.ops.lock().unwrap() = running();
    let app = app(&fake);
    let page = app.handle(&authed("/connections"));
    assert_eq!(page.status, 200);
    let html = page.body_text();
    assert_chrome(&html);
    assert_eq!(fake.ran("currentOp"), [doc! {"currentOp": 1, "$all": true}]);
    // By connection; the row that is not an operation is not one.
    assert!(at(&html, "<code>conn3</code>") < at(&html, "<code>conn7</code>"));
    assert!(at(&html, "<code>conn7</code>") < at(&html, "<code>conn9</code>"));
    assert!(!html.contains("a-session"));
    // What a client called itself and who it is are text.
    assert!(
        !html.contains("<b>app</b>") && !html.contains("ann<i>"),
        "{html}"
    );
    assert!(html.contains("&lt;b&gt;app&lt;&#x2f;b&gt;"));
    assert!(html.contains("<code>ann&lt;i&gt;@admin</code>"));
    // The command's name, not what it was asked with.
    assert!(html.contains("<code>find</code>") && !html.contains("hidden-filter"));
    assert!(html.contains("<span class=\"muted\">12s</span>"));
    assert!(html.contains("kill pending"));
    // The console's own operation is listed, marked, and can be killed
    // like the other; a connection running nothing has nothing to kill.
    assert_eq!(html.matches(OWN_OPERATION).count(), 1);
    assert!(at(&html, "<code>conn9</code>") < at(&html, OWN_OPERATION));
    let kills: Vec<String> = hx_gets(&html)
        .into_iter()
        .filter(|url| url.ends_with("/kill-confirm"))
        .collect();
    assert_eq!(
        kills,
        [
            "/connections/41/kill-confirm",
            "/connections/55/kill-confirm"
        ]
    );
    // The table asks for itself again.
    assert!(html.contains("hx-get=\"/connections/_rows\""));
    assert!(html.contains("hx-trigger=\"every 5s, connections-changed from:body\""));
    let rows = fragment(&app, "/connections/_rows");
    assert_eq!(rows.status, 200);
    let rows = rows.body_text();
    assert!(rows.trim_start().starts_with("<tbody"), "{rows}");
    assert!(rows.contains("hx-get=\"/connections/_rows\"") && !rows.contains("<aside"));
    assert!(rows.contains("<code>conn7</code>"));

    // Nothing running.
    fake.ops.lock().unwrap().clear();
    assert!(app
        .handle(&authed("/connections"))
        .body_text()
        .contains("Nothing is running."));
}

#[test]
fn an_operation_is_killed_after_its_id_is_typed() {
    let fake = Fake::with(&[]);
    *fake.ops.lock().unwrap() = running();
    let app = app(&fake);
    let modal = fragment(&app, "/connections/41/kill-confirm");
    assert_eq!(modal.status, 200);
    let html = modal.body_text();
    assert!(html.contains("data-confirm=\"41\""));
    assert!(html.contains("x-bind:disabled=\"confirm !== $root.dataset.confirm\""));
    assert!(html.contains("<code>conn7</code>") && html.contains("hx-delete=\"/connections/41\""));
    assert!(!html.contains("own operations"));
    // The console's own says what killing it ends.
    let own = fragment(&app, "/connections/55/kill-confirm").body_text();
    assert!(
        own.contains("one of the admin console's own operations"),
        "{own}"
    );
    // One that has ended since the page was drawn.
    let gone = fragment(&app, "/connections/999/kill-confirm").body_text();
    assert!(gone.contains("no longer running") && gone.contains("data-confirm=\"999\""));

    let killed = app.handle(&htmx("DELETE", "/connections/41", &[]));
    assert_eq!(killed.status, 200, "{}", killed.body_text());
    assert_eq!(killed.body_text(), "");
    assert_eq!(killed.header("HX-Trigger"), Some("connections-changed"));
    assert_eq!(fake.ran("killOp"), [doc! {"killOp": 1, "op": 41_i64}]);
    let rows = fragment(&app, "/connections/_rows").body_text();
    assert!(!rows.contains("conn7") && rows.contains("conn9"));

    // An id that is not a number names no operation, and nothing is sent.
    for request in [
        htmx("DELETE", "/connections/abc", &[]),
        authed("/connections/abc/kill-confirm"),
        htmx("DELETE", "/connections/4%201", &[]),
    ] {
        assert_eq!(app.handle(&request).status, 404);
    }
    assert_eq!(fake.ran("killOp").len(), 1);

    // The server's refusal, in its words, in a modal.
    fake.fault("killOp", Fault::Refuse("the <b>server</b> will not"));
    let refused = app.handle(&htmx("DELETE", "/connections/55", &[]));
    assert_eq!(refused.status, 400);
    assert_eq!(refused.header("HX-Retarget"), Some("#modal"));
    assert_eq!(refused.header("HX-Trigger"), None);
    let html = refused.body_text();
    assert!(
        html.contains("the &lt;b&gt;server&lt;&#x2f;b&gt; will not"),
        "{html}"
    );
}

#[test]
fn a_refused_list_is_said_once_and_not_asked_for_again() {
    let fake = Fake::with(&[("local", "oplog.rs", vec![])]);
    let app = app(&fake);
    for (command, page, rows) in [
        ("currentOp", "/connections", "/connections/_rows"),
        ("aggregate", "/cursors", "/cursors/_rows"),
        ("getLog", "/logs", "/logs/_lines"),
        ("find", "/oplog", "/oplog/_rows"),
    ] {
        fake.fault(command, Fault::Refuse("the <b>server</b> said no"));
        let refused = app.handle(&authed(page));
        assert_eq!(refused.status, 502, "{page}");
        let html = refused.body_text();
        assert_chrome(&html);
        assert!(
            html.contains("<div class=\"error\">the &lt;b&gt;server&lt;&#x2f;b&gt; said no</div>"),
            "{page}: {html}"
        );
        // A page that was refused does not ask again every few seconds.
        assert!(!html.contains(&format!("hx-get=\"{rows}")), "{page}");
        // A table that was listed and is refused later: the fragment says
        // so in a reply htmx swaps in (286 is its "stop polling"), and
        // that reply asks no more.
        let later = fragment(&app, rows);
        assert_eq!(later.status, 286, "{rows}");
        let html = later.body_text();
        assert!(
            html.contains("<div class=\"error\">the &lt;b&gt;server&lt;&#x2f;b&gt; said no</div>"),
            "{rows}: {html}"
        );
        assert!(
            !html.contains("hx-get") && !html.contains("hx-trigger"),
            "{rows}"
        );
        assert_eq!(later.header("HX-Retarget"), None);
        fake.faults.lock().unwrap().clear();
        assert_eq!(app.handle(&authed(page)).status, 200, "{page}");
    }
    // No reply at all is the error page, not an empty table.
    fake.fault("currentOp", Fault::Unreachable("gone"));
    assert_eq!(app.handle(&authed("/connections")).status, 500);
}

const HOSTILE_NS: &str = "shop.a\"b<img src=x onerror=alert(1)>' || alert(2) || '";
const BIG_CURSOR: i64 = 6_917_529_027_641_081_857;

fn when(n: i64) -> bson::DateTime {
    bson::DateTime::from_millis(1_797_784_595_000 + n * 1000)
}

fn idle_cursors() -> Vec<Document> {
    vec![
        doc! {"type": "idleCursor", "host": "fakehost:27018", "ns": "shop.orders",
        "planSummary": "COLLSCAN", "cursor": {"cursorId": BIG_CURSOR,
        "createdDate": when(0), "lastAccessDate": when(5), "nDocsReturned": 101_i64,
        "nBatchesReturned": 1_i64, "noCursorTimeout": false, "tailable": false,
        "awaitData": false,
        "originatingCommand": {"find": "orders", "filter": {"hidden-filter": 1}}}},
        doc! {"type": "idleCursor", "ns": "shop.$cmd.aggregate", "cursor": {"cursorId": 88_i64,
        "nDocsReturned": 0_i64, "nBatchesReturned": 3_i64, "noCursorTimeout": false,
        "tailable": true, "awaitData": true,
        "originatingCommand": {"aggregate": 1, "pipeline": [{"$changeStream": {}}],
        "cursor": {}, "comment": FEED_COMMENT}}},
        doc! {"type": "idleCursor", "ns": HOSTILE_NS, "cursor": {"cursorId": 90_i64,
        "noCursorTimeout": true, "originatingCommand": {"find": "x"}}},
    ]
}

#[test]
fn the_cursors_page_lists_the_open_cursors_and_marks_the_consoles_feed() {
    let fake = Fake::with(&[]);
    *fake.idle_cursors.lock().unwrap() = idle_cursors();
    // A cursor a `getMore` is reading now, and an operation with none.
    *fake.ops.lock().unwrap() = vec![
        doc! {"type": "op", "desc": "conn4", "connectionId": 4_i64, "opid": 70_i64,
        "active": true, "op": "getmore", "ns": "shop.orders", "command": {"getMore": 91_i64},
        "cursor": {"cursorId": 91_i64, "tailable": false,
        "originatingCommand": {"find": "orders"}}},
        doc! {"type": "op", "desc": "conn-plain", "connectionId": 5_i64, "opid": 71_i64,
        "active": true, "op": "command", "ns": "admin.$cmd", "command": {"aggregate": 1}},
    ];
    let app = app(&fake);
    let page = app.handle(&authed("/cursors"));
    assert_eq!(page.status, 200);
    let html = page.body_text();
    assert_chrome(&html);
    assert_eq!(
        fake.ran("aggregate"),
        [doc! {"aggregate": 1,
        "pipeline": [{"$currentOp": {"allUsers": true, "idleCursors": true}}], "cursor": {}}]
    );
    // Read to its end: the page leaves no cursor of its own behind.
    assert!(fake.cursors.lock().unwrap().is_empty());
    // By id, whole: 64 bits, as text.
    let big = format!("<code>{BIG_CURSOR}</code>");
    assert!(at(&html, "<code>88</code>") < at(&html, "<code>90</code>"));
    assert!(at(&html, "<code>90</code>") < at(&html, "<code>91</code>"));
    assert!(at(&html, "<code>91</code>") < at(&html, &big));
    assert!(!html.contains("conn-plain") && !html.contains("hidden-filter"));
    for badge in ["tailable", "awaitData", "noCursorTimeout", "in use"] {
        assert_eq!(
            html.matches(&format!("<span class=\"badge\">{badge}</span>"))
                .count(),
            1,
            "{badge}"
        );
    }
    assert!(html.contains("<span class=\"muted\">in 3</span>"));
    assert!(html.contains(&format!(
        "<code>{}</code>",
        when(5).try_to_rfc3339_string().unwrap()
    )));
    // The change stream viewer's cursor is marked, and listed all the same.
    assert_eq!(html.matches(OWN_CURSOR).count(), 1);
    assert!(at(&html, "<code>88</code>") < at(&html, OWN_CURSOR));
    assert!(at(&html, OWN_CURSOR) < at(&html, "<code>90</code>"));
    // A namespace is text, and its address holds it encoded.
    assert!(!html.contains("<img src=x"), "{html}");
    let kills: Vec<String> = hx_gets(&html)
        .into_iter()
        .filter(|url| url.contains("/kill-confirm"))
        .collect();
    assert_eq!(kills.len(), 4);
    for url in &kills {
        assert!(!url.contains(['\'', '"', '<', '>', ' ']), "{url}");
    }
    assert!(kills.contains(&format!(
        "/cursors/{BIG_CURSOR}/kill-confirm?ns=shop.orders"
    )));
    assert!(html.contains("hx-trigger=\"every 5s, cursors-changed from:body\""));
    let rows = fragment(&app, "/cursors/_rows").body_text();
    assert!(rows.trim_start().starts_with("<tbody") && rows.contains(&big));

    fake.idle_cursors.lock().unwrap().clear();
    fake.ops.lock().unwrap().clear();
    assert!(app
        .handle(&authed("/cursors"))
        .body_text()
        .contains("No cursors are open."));
}

#[test]
fn a_cursor_is_killed_after_its_namespace_is_typed() {
    let fake = Fake::with(&[]);
    *fake.idle_cursors.lock().unwrap() = idle_cursors();
    let app = app(&fake);
    let page = app.handle(&authed("/cursors")).body_text();
    let confirm = hx_gets(&page)
        .into_iter()
        .find(|url| url.starts_with("/cursors/90/kill-confirm?ns="))
        .expect("the hostile namespace's cursor is offered for killing");
    let modal = fragment(&app, &confirm);
    assert_eq!(modal.status, 200);
    let html = modal.body_text();
    assert!(!html.contains("<img src=x"), "{html}");
    // The namespace is in an attribute and in text, escaped; the
    // expression that compares it holds no part of it.
    assert_eq!(
        unescape(between(&html, "data-confirm=\"", "\"")),
        HOSTILE_NS
    );
    assert!(html.contains("x-bind:disabled=\"confirm !== $root.dataset.confirm\""));
    for attribute in ["x-data=\"", "@click=\"", "x-init=\"", "x-bind:disabled=\""] {
        for expression in html.split(attribute).skip(1) {
            let expression = expression.split('"').next().unwrap();
            assert!(!expression.contains("alert"), "{expression}");
        }
    }
    assert!(!html.contains("ends that live feed"));
    let delete = between(&html, "hx-delete=\"", "\"").to_string();
    assert!(!delete.contains(['\'', '<', '>', ' ']), "{delete}");
    let killed = app.handle(&htmx("DELETE", &delete, &[]));
    assert_eq!(killed.status, 200, "{}", killed.body_text());
    assert_eq!(killed.body_text(), "");
    assert_eq!(killed.header("HX-Trigger"), Some("cursors-changed"));
    // The command is run on the namespace's database, with a 64-bit id.
    assert_eq!(
        fake.ran("killCursors"),
        [doc! {"killCursors": HOSTILE_NS.strip_prefix("shop.").unwrap(), "cursors": [90_i64]}]
    );
    assert!(!fragment(&app, "/cursors/_rows")
        .body_text()
        .contains("<code>90</code>"));

    // Killed already: nothing was killed, and that is said.
    let again = app.handle(&htmx("DELETE", &delete, &[]));
    assert_eq!(again.status, 404);
    assert_eq!(again.header("HX-Retarget"), Some("#modal"));
    assert_eq!(again.header("HX-Trigger"), Some("cursors-changed"));
    assert!(again.body_text().contains("it was closed already"));
    let unlisted = fragment(&app, &confirm).body_text();
    assert!(unlisted.contains("no longer lists this cursor"));

    // The change stream viewer's own cursor says what killing it ends;
    // its namespace is the one `killCursors` takes for it.
    let own = fragment(&app, "/cursors/88/kill-confirm?ns=shop.%24cmd.aggregate").body_text();
    assert!(own.contains("that live feed"), "{own}");
    let feed = app.handle(&htmx("DELETE", "/cursors/88?ns=shop.%24cmd.aggregate", &[]));
    assert_eq!(feed.status, 200);
    assert_eq!(
        fake.ran("killCursors")[2],
        doc! {"killCursors": "$cmd.aggregate", "cursors": [88_i64]}
    );

    // What names no cursor sends nothing.
    let sent = fake.ran("killCursors").len();
    for (url, status) in [
        ("/cursors/abc?ns=shop.orders", 404),
        ("/cursors/7", 400),
        ("/cursors/7?ns=", 400),
        ("/cursors/7?ns=nodot", 400),
        ("/cursors/7?ns=.orders", 400),
    ] {
        let response = app.handle(&htmx("DELETE", url, &[]));
        assert_eq!(response.status, status, "{url}: {}", response.body_text());
    }
    assert_eq!(app.handle(&authed("/cursors/7/kill-confirm")).status, 400);
    assert_eq!(fake.ran("killCursors").len(), sent);

    fake.fault("killCursors", Fault::Refuse("not <i>yours</i>"));
    let refused = app.handle(&htmx(
        "DELETE",
        &format!("/cursors/{BIG_CURSOR}?ns=shop.orders"),
        &[],
    ));
    assert_eq!(refused.status, 400);
    assert!(refused
        .body_text()
        .contains("not &lt;i&gt;yours&lt;&#x2f;i&gt;"));
}

#[test]
fn the_log_is_shown_newest_first_as_text() {
    let fake = Fake::with(&[]);
    let app = app(&fake);
    let empty = app.handle(&authed("/logs"));
    assert_eq!(empty.status, 200);
    assert!(empty.body_text().contains("No log entries yet."));
    assert_eq!(fake.ran("getLog"), [doc! {"getLog": "global"}]);

    *fake.log.lock().unwrap() = vec![
        "{\"msg\":\"first\"}\n".to_string(),
        "{\"msg\":\"<script>alert(1)</script> & <b>bold</b>\"}\n".to_string(),
        // What a client can put in a log line: an escape sequence that
        // clears a terminal, a carriage return that overwrites the line,
        // a bell.
        "{\"msg\":\"\u{1b}[2Jwiped\rover\u{7}\"}\r\n".to_string(),
    ];
    let page = app.handle(&authed("/logs"));
    assert_eq!(page.status, 200);
    let html = page.body_text();
    assert_chrome(&html);
    assert!(at(&html, "wiped") < at(&html, "alert(1)"));
    assert!(at(&html, "alert(1)") < at(&html, "first&quot;"));
    assert!(html.contains("<span id=\"log-total\">3</span> lines written"));
    // Markup is text.
    assert!(!html.contains("<script>alert(1)") && !html.contains("<b>bold</b>"));
    assert!(html.contains("&lt;script&gt;alert(1)&lt;&#x2f;script&gt; &amp; &lt;b&gt;bold"));
    // No control character reaches the page: each is written out.
    assert!(!html.contains(['\u{1b}', '\r', '\u{7}']), "{html:?}");
    assert!(html.contains("\\u{1b}[2Jwiped\\u{d}over\\u{7}"), "{html}");
    // The lines ask for themselves again.
    assert!(html.contains("hx-get=\"/logs/_lines\""));
    assert!(html.contains("hx-trigger=\"every 2s\""));
    let lines = fragment(&app, "/logs/_lines");
    assert_eq!(lines.status, 200);
    let lines = lines.body_text();
    assert!(lines.contains("id=\"log-lines\"") && !lines.contains("<aside"));
    assert!(lines.contains("wiped") && lines.contains("hx-get=\"/logs/_lines\""));
}

fn oplog() -> Vec<Document> {
    [
        ("n", ""),
        ("i", "shop.orders"),
        ("u", "shop.orders"),
        ("d", "hr.people"),
        ("c", "shop.$cmd"),
    ]
    .iter()
    .zip(1_u32..)
    .map(|((op, ns), n)| {
        doc! {"op": *op, "ns": *ns, "o": {"_id": i64::from(n), "v": "<b>o</b>"},
        "ts": bson::Timestamp {time: 1_797_784_590 + n, increment: 1},
        "t": 1_i64, "v": 2_i64, "wall": when(i64::from(n))}
    })
    .collect()
}

#[test]
fn the_oplog_page_shows_the_newest_entries_with_its_filters() {
    let fake = Fake::with(&[("local", "oplog.rs", oplog())]);
    let app = app(&fake);
    let page = app.handle(&authed("/oplog"));
    assert_eq!(page.status, 200);
    let html = page.body_text();
    assert_chrome(&html);
    assert_eq!(
        fake.ran("find"),
        [doc! {"find": "oplog.rs", "filter": {}, "sort": {"$natural": -1}, "limit": 50_i64}]
    );
    // A `find` read to its end: nothing tails, and no cursor is left.
    assert!(fake.cursors.lock().unwrap().is_empty());
    assert!(fake.watching.lock().unwrap().is_empty());
    assert_eq!(fake.ran("getMore").len(), 1);
    // Newest first, each as canonical Extended JSON, as text.
    assert!(at(&html, "Timestamp(1797784595, 1)") < at(&html, "Timestamp(1797784591, 1)"));
    let text = unescape(&html);
    assert!(text.contains("\"$numberLong\": \"5\""), "{text}");
    assert!(text.contains("\"$timestamp\""));
    assert!(!html.contains("<b>o</b>"), "{html}");
    assert!(html.contains("<span class=\"badge\" title=\"command\">c</span>"));
    assert!(html.contains("<option value=\"50\" selected>last 50</option>"));
    assert_eq!(html.matches("checked />").count(), 0);
    assert!(html.contains("hx-get=\"/oplog/_rows?limit=50\""));
    assert!(html.contains("hx-trigger=\"every 5s ["));

    // A window, kinds of entry and a namespace; a kind that is none is
    // not asked for.
    let page = app.handle(&authed("/oplog?limit=2&op=i&op=u&op=zz&op=i&ns=shop.or"));
    assert_eq!(page.status, 200);
    let html = page.body_text();
    assert_eq!(
        fake.ran("find").last().unwrap(),
        &doc! {"find": "oplog.rs",
        "filter": {"op": {"$in": ["i", "u"]}, "ns": {"$regex": "shop\\.or"}},
        "sort": {"$natural": -1}, "limit": 2_i64}
    );
    assert!(at(&html, "title=\"update\">u<") < at(&html, "title=\"insert\">i<"));
    assert!(!html.contains("title=\"delete\">d<") && !html.contains("hr.people"));
    assert_eq!(html.matches("checked />").count(), 2);
    assert!(html.contains("<option value=\"2\" selected>last 2</option>"));
    assert!(html.contains("name=\"ns\" value=\"shop.or\""));
    // The table asks again for what the page asked for.
    assert!(
        unescape(&html).contains("hx-get=\"/oplog/_rows?limit=2&op=i&op=u&ns=shop.or\""),
        "{html}"
    );
    let rows = fragment(&app, "/oplog/_rows?limit=2&op=d");
    assert_eq!(rows.status, 200);
    let rows = rows.body_text();
    assert!(rows.trim_start().starts_with("<tbody") && rows.contains("hr.people"));
    assert!(!rows.contains("shop.orders"));
    assert!(rows.contains("hx-get=\"/oplog/_rows?limit=2&amp;op=d\""));
    assert!(fragment(&app, "/oplog/_rows?ns=nowhere")
        .body_text()
        .contains("No oplog entries match."));

    // The window has an end, and what is not a number is the default.
    for (asked, limit) in [
        ("999999", 5000_i64),
        ("abc", 50),
        ("0", 1),
        ("-4", 1),
        ("", 50),
    ] {
        app.handle(&authed(&format!("/oplog?limit={asked}")));
        assert_eq!(
            fake.ran("find").last().unwrap().get_i64("limit"),
            Ok(limit),
            "{asked}"
        );
    }
    // What is typed for the namespace is text: matched as it is, not as a
    // pattern, and shown escaped.
    let hostile = app
        .handle(&authed("/oplog?ns=%22%3E%3Cimg%20src%3Dx%3E.*"))
        .body_text();
    assert!(!hostile.contains("<img src=x>"), "{hostile}");
    assert_eq!(
        fake.ran("find").last().unwrap().get_document("filter"),
        Ok(&doc! {"ns": {"$regex": "\"><img src=x>\\.\\*"}})
    );
}

fn profiled() -> Vec<Document> {
    vec![
        doc! {"op": "query", "ns": "shop.orders", "command": {"find": "orders"}, "millis": 7,
        "ts": when(1), "client": "10.0.0.5", "appName": "<b>a</b>", "allUsers": [], "user": ""},
        doc! {"op": "command", "ns": "shop.$cmd", "command": {"collMod": "orders"},
        "millis": 0, "ts": when(2), "client": "10.0.0.5", "allUsers": [], "user": "ann@admin",
        "ok": 0.0, "errMsg": "bad <i>thing</i>", "errName": "BadValue", "errCode": 2},
    ]
}

fn levels_set(fake: &Fake) -> Vec<Document> {
    fake.ran("profile")
        .into_iter()
        .filter(|command| command.get_i32("profile") != Ok(-1))
        .collect()
}

#[test]
fn the_profiler_page_shows_and_sets_the_level_and_lists_the_entries() {
    let fake = Fake::with(&[("shop", "system.profile", profiled())]);
    let app = app(&fake);
    // `admin` when no database is named, as mongod keeps its users there.
    let page = app.handle(&authed("/profiler"));
    assert_eq!(page.status, 200);
    let html = page.body_text();
    assert_chrome(&html);
    assert_eq!(fake.ran("profile"), [doc! {"profile": -1}]);
    assert!(html.contains("name=\"db\" value=\"admin\""));
    assert!(html.contains("<option value=\"0\" selected>"));
    assert!(html.contains("name=\"slowms\" inputmode=\"numeric\" value=\"100\""));
    assert!(html.contains("name=\"sample_rate\" inputmode=\"decimal\" value=\"1\""));
    assert!(html.contains("Profiling is off for this database"));
    assert!(html.contains("name=\"admin_token\" value=\"test-token\""));

    let page = app.handle(&authed("/profiler?db=shop")).body_text();
    assert_eq!(
        fake.ran("find").last().unwrap(),
        &doc! {"find": "system.profile", "filter": {}, "sort": {"$natural": -1},
        "limit": 50_i64}
    );
    // Newest first; an entry says `ok` only when the operation failed.
    assert!(at(&page, "shop.$cmd") < at(&page, "<code>shop.orders</code>"));
    assert_eq!(page.matches("badge-error").count(), 1);
    assert!(page.contains("title=\"bad &lt;i&gt;thing&lt;&#x2f;i&gt;\">err</span>"));
    assert!(page.contains("<span class=\"badge\">ok</span>"));
    assert!(page.contains("<code>ann@admin</code>"));
    assert!(
        !page.contains("<b>a</b>") && !page.contains("<i>thing</i>"),
        "{page}"
    );

    // The level is this database's; the threshold and the rate go with it.
    let set = app.handle(&form(
        "/profiler?db=shop",
        &[("level", "2"), ("slowms", " 5 "), ("sample_rate", "0.5")],
    ));
    assert_eq!(set.status, 303, "{}", set.body_text());
    let location = set.header("Location").unwrap().to_string();
    assert!(
        location.starts_with("/profiler?db=shop&notice="),
        "{location}"
    );
    assert_eq!(
        levels_set(&fake),
        [doc! {"profile": 2, "slowms": 5_i64, "sampleRate": 0.5}]
    );
    let after = app.handle(&authed(&location)).body_text();
    assert!(after.contains("<div class=\"notice\">Profiling level of shop set to 2.</div>"));
    assert!(after.contains("<option value=\"2\" selected>"));
    assert!(after.contains("value=\"5\"") && after.contains("value=\"0.5\""));
    // Another database has its own level and the server's threshold.
    let other = app.handle(&authed("/profiler?db=hr")).body_text();
    assert!(other.contains("<option value=\"0\" selected>") && other.contains("value=\"5\""));
    // The fields left empty are left out of the command.
    let level_only = app.handle(&form("/profiler?db=hr", &[("level", "1")]));
    assert_eq!(level_only.status, 303);
    assert_eq!(levels_set(&fake)[1], doc! {"profile": 1});

    // What is mistyped is said, all of it, with what was typed; nothing
    // is sent.
    let mistyped = app.handle(&form(
        "/profiler?db=shop",
        &[("level", "7"), ("slowms", "fast"), ("sample_rate", "often")],
    ));
    assert_eq!(mistyped.status, 400);
    let html = mistyped.body_text();
    assert_chrome(&html);
    for said in [
        "Level must be 0, 1 or 2.",
        "slowms must be a whole number of milliseconds.",
        "sampleRate must be a number.",
    ] {
        assert!(
            html.contains(&format!("<div class=\"error\">{said}</div>")),
            "{said}"
        );
    }
    assert!(html.contains("value=\"fast\"") && html.contains("value=\"often\""));
    assert_eq!(levels_set(&fake).len(), 2);
    // What the server refuses is said in its words.
    let refused = app.handle(&form(
        "/profiler?db=shop",
        &[("level", "1"), ("sample_rate", "2")],
    ));
    assert_eq!(refused.status, 400);
    let html = refused.body_text();
    assert!(
        html.contains("&#x27;sampleRate&#x27; must be between 0.0 and 1.0 inclusive"),
        "{html}"
    );
    assert!(html.contains("inputmode=\"decimal\" value=\"2\""));
    assert!(html.contains("<option value=\"1\" selected>"));

    // A database's name is text.
    let hostile = app.handle(&authed("/profiler?db=%3Cb%3Ex%3C%2Fb%3E%22"));
    assert_eq!(hostile.status, 200);
    let html = hostile.body_text();
    assert!(!html.contains("<b>x</b>"), "{html}");
    assert!(html.contains("action=\"/profiler?db=%3Cb%3Ex%3C%2Fb%3E%22\""));
}

// ---- slice 7: users and roles ---------------------------------------------

/// The role boxes of a form: each one's label, its value, and whether it
/// is ticked.
fn role_boxes(html: &str) -> Vec<(String, String, bool)> {
    html.split("type=\"checkbox\"")
        .skip(1)
        .map(|rest| {
            let one = rest.split("</label>").next().unwrap();
            (
                unescape(between(one, "<code>", "</code>")),
                unescape(between(one, "value=\"", "\"")),
                one.contains("checked"),
            )
        })
        .collect()
}

fn box_value(html: &str, label: &str) -> String {
    role_boxes(html)
        .into_iter()
        .find(|(have, _, _)| have == label)
        .unwrap_or_else(|| panic!("no box for {label} in {html}"))
        .1
}

fn role(name: &str, db: &str) -> Bson {
    Bson::Document(doc! {"role": name, "db": db})
}

fn roles_of_user(fake: &Fake, db: &str, user: &str) -> Vec<Bson> {
    fake.users.lock().unwrap()[&(db.to_string(), user.to_string())]
        .roles
        .clone()
}

const PASSWORDS: [&str; 4] = [
    "s3cret-Pw!first",
    "s3cret-Pw!second",
    "s3cret-Pw!third",
    "s3cret-Pw!fourth",
];

fn assert_no_password(what: &str, response: &Response) {
    let body = response.body_text();
    for password in PASSWORDS {
        assert!(!body.contains(password), "{what} holds {password}: {body}");
        for (name, value) in &response.headers {
            assert!(!value.contains(password), "{what}: {name} holds {password}");
        }
    }
}

#[test]
fn a_user_is_created_with_roles_and_listed() {
    let fake = Fake::with(&[]);
    let app = app(&fake);
    let page = app.handle(&authed("/users"));
    assert_eq!(page.status, 200);
    let html = page.body_text();
    assert_chrome(&html);
    assert_eq!(fake.ran("usersInfo"), [doc! {"usersInfo": 1}]);
    assert!(html.contains("No users on this database."));
    // This server has no access control, and the page says so.
    assert!(html.contains("id=\"auth-off\"") && html.contains("Access control is off"));
    // The password field: masked, never filled in, never remembered.
    assert!(html.contains(
        "<input type=\"password\" name=\"password\" required autocomplete=\"new-password\" />"
    ));
    assert!(html.contains("name=\"admin_token\" value=\"test-token\""));
    assert!(html.contains("action=\"/users?db=admin\""));
    // The roles offered are the ones the server lists for the database.
    let boxes = role_boxes(&html);
    let labels: Vec<&str> = boxes.iter().map(|(label, _, _)| label.as_str()).collect();
    assert_eq!(labels, ["dbAdmin", "read", "readWrite", "root"]);
    assert!(boxes.iter().all(|(_, _, ticked)| !ticked));

    let created = app.handle(&form(
        "/users",
        &[
            ("username", "ann"),
            ("password", PASSWORDS[0]),
            ("roles", &box_value(&html, "read")),
            ("roles", &box_value(&html, "dbAdmin")),
            (
                "more_roles",
                "[{\"role\": \"readWrite\", \"db\": \"shop\"}, \"read\"]",
            ),
        ],
    ));
    assert_eq!(created.status, 303, "{}", created.body_text());
    assert_no_password("the redirect", &created);
    let location = created.header("Location").unwrap().to_string();
    assert!(
        location.starts_with("/users?db=admin&notice="),
        "{location}"
    );
    // One command, the user's own, with the password and each role once.
    let sent = fake.ran("createUser");
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].get_str("createUser"), Ok("ann"));
    assert_eq!(sent[0].get_str("pwd"), Ok(PASSWORDS[0]));
    assert_eq!(
        sent[0].get_array("roles").unwrap(),
        &vec![
            role("read", "admin"),
            role("dbAdmin", "admin"),
            role("readWrite", "shop"),
            Bson::String("read".to_string()),
        ]
    );
    let after = app.handle(&authed(&location));
    assert_eq!(after.status, 200);
    assert_no_password("the page", &after);
    let html = after.body_text();
    assert!(html.contains("<div class=\"notice\">Created user ann.</div>"));
    assert!(html.contains("<code>ann</code>"));
    for binding in ["read@admin", "dbAdmin@admin", "readWrite@shop"] {
        assert!(
            html.contains(&format!("<span class=\"badge\">{binding}</span>")),
            "{binding}"
        );
    }
    for control in ["password", "roles", "drop-confirm"] {
        assert!(hx_gets(&html).contains(&format!("/users/admin/ann/{control}")));
    }
    // Users are a database's: another database has its own.
    let shop = app.handle(&authed("/users?db=shop")).body_text();
    assert!(shop.contains("No users on this database.") && shop.contains("value=\"shop\""));
    assert!(!role_boxes(&shop)
        .iter()
        .any(|(label, _, _)| label == "root"));
    // Nothing of this is a query: the history is as it was.
    assert!(kept(&fake).is_empty());
}

#[test]
fn a_create_that_is_refused_comes_back_without_the_password() {
    let fake = Fake::with(&[]);
    let app = app(&fake);
    let read = box_value(&app.handle(&authed("/users")).body_text(), "read");
    let made = app.handle(&form(
        "/users",
        &[("username", "ann"), ("password", PASSWORDS[0])],
    ));
    assert_eq!(made.status, 303);
    // The server's refusal, in its words: the name and the roles that
    // were typed are in the form again, the password is not.
    let again = app.handle(&form(
        "/users",
        &[
            ("username", "ann"),
            ("password", PASSWORDS[1]),
            ("roles", &read),
            ("more_roles", "[\"dbAdmin\"]"),
        ],
    ));
    assert_eq!(again.status, 400);
    assert_no_password("a refused create", &again);
    let html = again.body_text();
    assert_chrome(&html);
    assert!(
        html.contains("<div class=\"error\">User &quot;ann@admin&quot; already exists</div>"),
        "{html}"
    );
    assert!(html.contains("name=\"username\" value=\"ann\""));
    assert!(html.contains("value=\"[&quot;dbAdmin&quot;]\""));
    let ticked: Vec<String> = role_boxes(&html)
        .into_iter()
        .filter(|(_, _, ticked)| *ticked)
        .map(|(label, _, _)| label)
        .collect();
    assert_eq!(ticked, ["read"]);
    assert!(html.contains(
        "<input type=\"password\" name=\"password\" required autocomplete=\"new-password\" />"
    ));
    assert_eq!(html.matches("type=\"password\"").count(), 1);

    // A role the server does not have.
    let no_role = app.handle(&form(
        "/users",
        &[
            ("username", "bob"),
            ("password", PASSWORDS[2]),
            ("more_roles", "[\"nope\"]"),
        ],
    ));
    assert_eq!(no_role.status, 400);
    assert_no_password("an unknown role", &no_role);
    assert!(no_role
        .body_text()
        .contains("Could not find role: nope@admin"));

    // What the console can see is missing or mistyped is not sent at all.
    let sent = fake.ran("createUser").len();
    for (fields, said) in [
        (
            vec![("username", ""), ("password", PASSWORDS[3])],
            "A user name and a password are required.",
        ),
        (
            vec![("username", "carl"), ("password", "")],
            "A user name and a password are required.",
        ),
        (
            vec![
                ("username", "carl"),
                ("password", PASSWORDS[3]),
                ("more_roles", "{\"role\": \"read\"}"),
            ],
            "More roles must be a JSON array.",
        ),
        (
            vec![
                ("username", "carl"),
                ("password", PASSWORDS[3]),
                ("more_roles", "[nope"),
            ],
            "More roles is not valid JSON",
        ),
        (
            vec![
                ("username", "carl"),
                ("password", PASSWORDS[3]),
                ("roles", "read@admin"),
            ],
            "A role in the form could not be read.",
        ),
    ] {
        let response = app.handle(&form("/users", &fields));
        assert_eq!(response.status, 400, "{said}");
        assert_no_password(said, &response);
        assert!(response.body_text().contains(said), "{said}");
    }
    assert_eq!(fake.ran("createUser").len(), sent);
    assert!(!fake
        .users
        .lock()
        .unwrap()
        .contains_key(&("admin".to_string(), "carl".to_string())));

    // The roles could not be listed: the form still names them by hand.
    fake.fault("rolesInfo", Fault::Refuse("no roles for <b>you</b>"));
    let page = app.handle(&authed("/users"));
    assert_eq!(page.status, 200);
    let html = page.body_text();
    assert!(html.contains("did not list this database's roles"));
    assert!(html.contains("no roles for &lt;b&gt;you&lt;&#x2f;b&gt;"));
    assert!(role_boxes(&html).is_empty());
}

#[test]
fn a_password_is_changed_in_a_modal_that_never_shows_one() {
    let fake = Fake::with(&[]);
    let app = app(&fake);
    app.handle(&form(
        "/users",
        &[("username", "ann"), ("password", PASSWORDS[0])],
    ));
    let before = fake.users.lock().unwrap()[&("admin".to_string(), "ann".to_string())]
        .credentials
        .clone();
    let modal = fragment(&app, "/users/admin/ann/password");
    assert_eq!(modal.status, 200);
    let html = modal.body_text();
    assert!(html.contains("hx-post=\"/users/admin/ann/password\""));
    assert!(html.contains("<code>ann@admin</code>"));
    for name in ["password", "confirm"] {
        assert!(html.contains(&format!(
            "<input type=\"password\" name=\"{name}\" required autocomplete=\"new-password\" />"
        )));
    }

    // Typed twice, differently; or not typed: the modal again, empty.
    for (fields, said) in [
        (
            [("password", PASSWORDS[1]), ("confirm", PASSWORDS[2])],
            "Passwords do not match.",
        ),
        ([("password", ""), ("confirm", "")], "Password is required."),
    ] {
        let response = app.handle(&htmx("POST", "/users/admin/ann/password", &fields));
        assert_eq!(response.status, 400);
        assert_eq!(response.header("HX-Retarget"), Some("#modal"));
        assert_no_password(said, &response);
        let html = response.body_text();
        assert!(
            html.contains(&format!("<div class=\"error\">{said}</div>")),
            "{html}"
        );
        assert!(!html.contains(" value=\""), "{html}");
    }
    assert!(fake.ran("updateUser").is_empty());

    let changed = app.handle(&htmx(
        "POST",
        "/users/admin/ann/password",
        &[("password", PASSWORDS[1]), ("confirm", PASSWORDS[1])],
    ));
    assert_eq!(changed.status, 200, "{}", changed.body_text());
    assert_eq!(changed.body_text(), "");
    assert_eq!(changed.header("HX-Trigger"), Some("user-changed"));
    assert_no_password("a changed password", &changed);
    assert_eq!(
        fake.ran("updateUser"),
        [doc! {"updateUser": "ann", "pwd": PASSWORDS[1]}]
    );
    let after = fake.users.lock().unwrap()[&("admin".to_string(), "ann".to_string())]
        .credentials
        .clone();
    assert!(before != after, "the stored credentials did not change");

    // The server's refusal: its words, and still no password.
    let missing = app.handle(&htmx(
        "POST",
        "/users/admin/nobody/password",
        &[("password", PASSWORDS[2]), ("confirm", PASSWORDS[2])],
    ));
    assert_eq!(missing.status, 400);
    assert_eq!(missing.header("HX-Retarget"), Some("#modal"));
    assert_no_password("a refused change", &missing);
    assert!(missing
        .body_text()
        .contains("<div class=\"error\">User nobody@admin not found</div>"));
    assert!(kept(&fake).is_empty());
}

#[test]
fn a_users_roles_are_replaced_by_the_ones_ticked() {
    let fake = Fake::with(&[]);
    let app = app(&fake);
    app.handle(&form(
        "/users",
        &[
            ("username", "ann"),
            ("password", PASSWORDS[0]),
            (
                "more_roles",
                "[\"read\", {\"role\": \"readWrite\", \"db\": \"shop\"}]",
            ),
        ],
    ));
    let modal = fragment(&app, "/users/admin/ann/roles");
    assert_eq!(modal.status, 200);
    assert_eq!(
        fake.ran("usersInfo").last().unwrap(),
        &doc! {"usersInfo": {"user": "ann", "db": "admin"}}
    );
    let html = modal.body_text();
    assert!(html.contains("hx-post=\"/users/admin/ann/roles\""));
    // The database's roles, and every role the user has, wherever it is:
    // applying the form as it stands changes nothing.
    let boxes = role_boxes(&html);
    let shown: Vec<(&str, bool)> = boxes
        .iter()
        .map(|(label, _, ticked)| (label.as_str(), *ticked))
        .collect();
    assert_eq!(
        shown,
        [
            ("dbAdmin@admin", false),
            ("read@admin", true),
            ("readWrite@admin", false),
            ("root@admin", false),
            ("readWrite@shop", true),
        ]
    );
    let unchanged: Vec<(&str, &str)> = boxes
        .iter()
        .filter(|(_, _, ticked)| *ticked)
        .map(|(_, value, _)| ("roles", value.as_str()))
        .collect();
    let applied = app.handle(&htmx("POST", "/users/admin/ann/roles", &unchanged));
    assert_eq!(applied.status, 200, "{}", applied.body_text());
    assert_eq!(applied.header("HX-Redirect"), Some("/users?db=admin"));
    assert_eq!(
        roles_of_user(&fake, "admin", "ann"),
        [role("read", "admin"), role("readWrite", "shop")]
    );

    // Other boxes, and a role named by hand: one command, which is the
    // whole change.
    let applied = app.handle(&htmx(
        "POST",
        "/users/admin/ann/roles",
        &[
            ("roles", &box_value(&html, "dbAdmin@admin")),
            ("roles", &box_value(&html, "readWrite@shop")),
            ("more_roles", "[{\"role\": \"read\", \"db\": \"hr\"}]"),
        ],
    ));
    assert_eq!(applied.status, 200, "{}", applied.body_text());
    let wanted = vec![
        role("dbAdmin", "admin"),
        role("readWrite", "shop"),
        role("read", "hr"),
    ];
    assert_eq!(
        fake.ran("updateUser").last().unwrap(),
        &doc! {"updateUser": "ann", "roles": wanted.clone()}
    );
    assert_eq!(roles_of_user(&fake, "admin", "ann"), wanted);
    // No box ticked is no roles.
    let none = app.handle(&htmx("POST", "/users/admin/ann/roles", &[]));
    assert_eq!(none.status, 200);
    assert!(roles_of_user(&fake, "admin", "ann").is_empty());

    // What the server refuses changes nothing, and is said in a modal.
    let refused = app.handle(&htmx(
        "POST",
        "/users/admin/ann/roles",
        &[("more_roles", "[\"<b>nope</b>\"]")],
    ));
    assert_eq!(refused.status, 400);
    assert_eq!(refused.header("HX-Retarget"), Some("#modal"));
    assert_eq!(refused.header("HX-Redirect"), None);
    let html = refused.body_text();
    assert!(
        html.contains("Could not find role: &lt;b&gt;nope&lt;&#x2f;b&gt;@admin"),
        "{html}"
    );
    let mistyped = app.handle(&htmx(
        "POST",
        "/users/admin/ann/roles",
        &[("more_roles", "\"read\"")],
    ));
    assert_eq!(mistyped.status, 400);
    assert!(mistyped
        .body_text()
        .contains("More roles must be a JSON array."));
    // The modal of a user who is not there.
    assert_eq!(fragment(&app, "/users/admin/nobody/roles").status, 404);
}

const HOSTILE_USER: &str = "x' || alert(1) || '<img src=x onerror=alert(2)>\"/..";

#[test]
fn a_user_is_dropped_after_its_name_is_typed_and_a_hostile_name_is_text() {
    let fake = Fake::with(&[]);
    fake.users.lock().unwrap().insert(
        ("shop".to_string(), HOSTILE_USER.to_string()),
        User {
            credentials: credentials_of("pw"),
            roles: vec![role("<b>r</b>", "<i>d</i>")],
            reads: Some(Vec::new()),
        },
    );
    let app = app(&fake);
    let page = app.handle(&authed("/users?db=shop")).body_text();
    assert!(
        !page.contains("<img src=x") && !page.contains("<b>r</b>"),
        "{page}"
    );
    assert!(page.contains("&lt;b&gt;r&lt;&#x2f;b&gt;@&lt;i&gt;d&lt;&#x2f;i&gt;"));
    let controls: Vec<String> = hx_gets(&page)
        .into_iter()
        .filter(|url| url.starts_with("/users/shop/"))
        .collect();
    assert_eq!(controls.len(), 3);
    for url in &controls {
        // One path segment, encoded: no quote, no bracket, no slash.
        assert!(!url.contains(['\'', '"', '<', '>', ' ']), "{url}");
        assert_eq!(url.matches('/').count(), 4, "{url}");
    }
    // Each modal shows the name as text, and none of it in an expression.
    for url in &controls {
        let modal = fragment(&app, url);
        assert_eq!(modal.status, 200, "{url}");
        let html = modal.body_text();
        assert!(
            !html.contains("<img src=x") && !html.contains("<b>r</b>"),
            "{url}: {html}"
        );
        for attribute in ["x-data=\"", "@click=\"", "x-init=\"", "x-bind:disabled=\""] {
            for expression in html.split(attribute).skip(1) {
                let expression = expression.split('"').next().unwrap();
                assert!(!expression.contains("alert"), "{url}: {expression}");
            }
        }
    }
    let confirm = controls
        .iter()
        .find(|url| url.ends_with("/drop-confirm"))
        .unwrap();
    let html = fragment(&app, confirm).body_text();
    assert_eq!(
        unescape(between(&html, "data-confirm=\"", "\"")),
        HOSTILE_USER
    );
    assert!(html.contains("x-bind:disabled=\"confirm !== $root.dataset.confirm\""));
    // Without access control no one is logged in: no one drops themselves.
    assert!(!html.contains("the user you are logged in as"));
    let delete = between(&html, "hx-delete=\"", "\"").to_string();
    let dropped = app.handle(&htmx("DELETE", &delete, &[]));
    assert_eq!(dropped.status, 200, "{}", dropped.body_text());
    assert_eq!(
        dropped.header("HX-Redirect"),
        Some(listing(&delete).as_str())
    );
    assert_eq!(fake.ran("dropUser"), [doc! {"dropUser": HOSTILE_USER}]);
    assert!(fake.users.lock().unwrap().is_empty());

    // Dropped already: the server's words, in a modal.
    let again = app.handle(&htmx("DELETE", &delete, &[]));
    assert_eq!(again.status, 400);
    assert_eq!(again.header("HX-Retarget"), Some("#modal"));
    assert_eq!(again.header("HX-Redirect"), None);
    let html = again.body_text();
    assert!(!html.contains("<img src=x"), "{html}");
    assert!(html.contains("not found"));
}

#[test]
fn a_password_the_server_quotes_in_its_refusal_is_not_passed_on() {
    let fake = shop_and_hr();
    let app = app(&fake);
    let reader = log_in(&app, "reader", "reader-pw");
    let cookies = format!("{TOKEN_COOKIE}; {SESSION}={reader}");
    // With access control the page does not say it is off.
    let page = app.handle(&visit("/users?db=shop", &reader));
    assert_eq!(page.status, 200);
    assert!(!page.body_text().contains("auth-off"));

    // This fake quotes the whole command when it refuses one, as a server
    // may. `reader` may not create a user.
    let refused = app.handle(
        &form(
            "/users?db=shop",
            &[
                ("username", "made"),
                ("password", PASSWORDS[0]),
                ("more_roles", "[\"read\"]"),
            ],
        )
        .with_header("Cookie", &cookies),
    );
    assert_eq!(refused.status, 403);
    // The server was sent the password, and said it back.
    assert_eq!(fake.ran("createUser")[0].get_str("pwd"), Ok(PASSWORDS[0]));
    assert_no_password("the refusal of a create", &refused);
    let html = refused.body_text();
    assert_chrome(&html);
    assert!(html.contains("<div class=\"error\">not authorized on shop to execute command"));
    assert!(html.contains("&lt;redacted&gt;"), "{html}");
    assert!(html.contains("name=\"username\" value=\"made\""));

    let refused = app.handle(
        &htmx(
            "POST",
            "/users/shop/made/password",
            &[("password", PASSWORDS[1]), ("confirm", PASSWORDS[1])],
        )
        .with_header("Cookie", &cookies),
    );
    assert_eq!(refused.status, 403);
    assert_eq!(fake.ran("updateUser")[0].get_str("pwd"), Ok(PASSWORDS[1]));
    assert_no_password("the refusal of a change", &refused);
    let html = refused.body_text();
    assert!(html.contains("not authorized on shop to execute command"));
    assert!(html.contains("&lt;redacted&gt;"), "{html}");
    assert!(kept(&fake).is_empty());
}

#[test]
fn a_user_who_drops_themselves_is_sent_to_the_login() {
    let fake = shop_and_hr();
    let app = app(&fake);
    let root = log_in(&app, "root", "root-pw");
    let cookies = format!("{TOKEN_COOKIE}; {SESSION}={root}");
    let as_root = |request: Request| app.handle(&request.with_header("Cookie", &cookies));

    // The modal says whose user this is; another user's does not.
    let own = as_root(htmx("GET", "/users/admin/root/drop-confirm", &[]));
    assert!(own.body_text().contains("the user you are logged in as"));
    let other = as_root(htmx("GET", "/users/admin/reader/drop-confirm", &[]));
    assert!(!other.body_text().contains("the user you are logged in as"));
    // A user of the same name in another database is another user.
    let namesake = as_root(htmx("GET", "/users/shop/root/drop-confirm", &[]));
    assert!(!namesake
        .body_text()
        .contains("the user you are logged in as"));

    // Dropping another user leaves the session as it was.
    let dropped = as_root(htmx("DELETE", "/users/admin/reader", &[]));
    assert_eq!(dropped.status, 200);
    assert_eq!(dropped.header("HX-Redirect"), Some("/users?db=admin"));
    assert_eq!(app.handle(&visit("/users", &root)).status, 200);
    // So does a drop of oneself that the server refuses.
    fake.fault("dropUser", Fault::Refuse("not now"));
    let refused = as_root(htmx("DELETE", "/users/admin/root", &[]));
    assert_eq!(refused.status, 400);
    assert_eq!(refused.header("HX-Redirect"), None);
    assert_eq!(app.handle(&visit("/users", &root)).status, 200);
    fake.faults.lock().unwrap().clear();

    // The last root user drops themselves: the server allows it, as
    // mongod does, and the session is over.
    let dropped = as_root(htmx("DELETE", "/users/admin/root", &[]));
    assert_eq!(dropped.status, 200, "{}", dropped.body_text());
    assert_eq!(dropped.header("HX-Redirect"), Some("/login"));
    assert_eq!(dropped.header("HX-Refresh"), None);
    assert!(
        dropped
            .headers
            .iter()
            .any(|(name, value)| name == "Set-Cookie"
                && value.starts_with(&format!("{SESSION}=;"))
                && value.contains("Max-Age=0")),
        "{:?}",
        dropped.headers
    );
    assert!(fake.users.lock().unwrap().is_empty());
    for url in ["/", "/users", "/db"] {
        let next = app.handle(&visit(url, &root));
        assert_eq!(next.status, 303, "{url}");
        assert_eq!(next.header("Location"), Some("/login"));
    }
}

#[test]
fn a_user_demoted_or_dropped_under_their_session_gets_the_servers_403() {
    let fake = shop_and_hr();
    let app = app(&fake);
    let root = log_in(&app, "root", "root-pw");
    let cookies = format!("{TOKEN_COOKIE}; {SESSION}={root}");
    // `root` takes every role from themselves.
    let demoted =
        app.handle(&htmx("POST", "/users/admin/root/roles", &[]).with_header("Cookie", &cookies));
    assert_eq!(demoted.status, 200, "{}", demoted.body_text());
    assert_eq!(demoted.header("HX-Redirect"), Some("/users?db=admin"));
    // The page the browser then reloads is the server's refusal, whole:
    // the chrome, who is logged in, and the words.
    for url in ["/users", "/roles", "/connections", "/logs"] {
        let next = app.handle(&visit(url, &root));
        assert_eq!(next.status, 403, "{url}");
        let html = next.body_text();
        assert_chrome(&html);
        assert!(html.contains("root@admin"), "{url}");
        assert!(
            html.contains("not authorized on admin to execute command"),
            "{url}: {html}"
        );
        assert!(!html.contains("hx-trigger=\"every"), "{url}");
    }

    // Dropped by someone else while logged in: every command is refused,
    // and each page says so.
    let reader = log_in(&app, "reader", "reader-pw");
    assert_eq!(app.handle(&visit("/db/shop", &reader)).status, 200);
    fake.users
        .lock()
        .unwrap()
        .remove(&("admin".to_string(), "reader".to_string()));
    for url in ["/db/shop", "/users?db=shop", "/oplog"] {
        let next = app.handle(&visit(url, &reader));
        assert_eq!(next.status, 403, "{url}");
        let html = next.body_text();
        assert_chrome(&html);
        assert!(html.contains("requires authentication"), "{url}: {html}");
    }
}

#[test]
fn each_operations_and_users_page_is_the_servers_refusal_for_a_user_who_may_not() {
    let fake = Fake::with_auth(&[
        ("shop", "orders", numbered(1)),
        ("local", "oplog.rs", oplog()),
    ]);
    *fake.ops.lock().unwrap() = running();
    *fake.log.lock().unwrap() = vec!["a line of the <log>\n".to_string()];
    let app = app(&fake);
    let pages = [
        "/connections",
        "/cursors",
        "/logs",
        "/oplog",
        "/profiler",
        "/users",
        "/roles",
    ];
    // The token and no session: the login, and nothing is asked.
    for url in pages {
        let response = app.handle(&authed(url));
        assert_eq!(response.status, 303, "{url}");
        assert_eq!(response.header("Location"), Some("/login"));
    }
    assert!(fake.seen.lock().unwrap().is_empty());

    // `reader` reads `shop`: none of these is theirs to see.
    let reader = log_in(&app, "reader", "reader-pw");
    for url in pages {
        let response = app.handle(&visit(url, &reader));
        assert_eq!(response.status, 403, "{url}");
        let html = response.body_text();
        assert_chrome(&html);
        assert!(html.contains("reader@admin"), "{url}");
        assert!(
            html.contains("<div class=\"error\">not authorized on "),
            "{url}: {html}"
        );
        assert!(
            !html.contains("conn7") && !html.contains("a line of the"),
            "{url}"
        );
        assert!(!html.contains("Timestamp("), "{url}");
        assert!(!html.contains("hx-trigger=\"every"), "{url}");
    }
    // The modals of what they may not see, and the kills.
    for url in [
        "/connections/41/kill-confirm",
        "/cursors/7/kill-confirm?ns=hr.people",
        "/users/admin/root/roles",
        "/roles/admin/auditor/edit",
    ] {
        let response = app.handle(&visit(url, &reader).with_header("HX-Request", "true"));
        assert_eq!(response.status, 403, "{url}: {}", response.body_text());
        assert_eq!(response.header("HX-Retarget"), Some("#modal"));
    }
    let cookies = format!("{TOKEN_COOKIE}; {SESSION}={reader}");
    let kill = app.handle(&htmx("DELETE", "/connections/41", &[]).with_header("Cookie", &cookies));
    assert_eq!(kill.status, 403);
    assert_eq!(fake.ops.lock().unwrap().len(), running().len());

    // `root` sees each of them.
    let root = log_in(&app, "root", "root-pw");
    for url in pages {
        let response = app.handle(&visit(url, &root));
        assert_eq!(response.status, 200, "{url}: {}", response.body_text());
        assert!(response.body_text().contains("root@admin"));
    }
    // And each is that user's own command: the user's connection ran it.
    let users = app.handle(&visit("/users", &root)).body_text();
    assert!(users.contains("<code>reader</code>") && users.contains("read@shop"));
}

const HOSTILE_ROLE: &str = "r' || alert(1) || '<img src=x onerror=alert(2)>\"/..";

#[test]
fn the_roles_page_lists_roles_with_what_they_allow_and_creates_one() {
    let fake = Fake::with(&[]);
    let app = app(&fake);
    let page = app.handle(&authed("/roles?db=shop"));
    assert_eq!(page.status, 200);
    let html = page.body_text();
    assert_chrome(&html);
    assert_eq!(
        fake.ran("rolesInfo"),
        [doc! {"rolesInfo": 1, "showBuiltinRoles": true, "showPrivileges": true}]
    );
    // The server's own roles, with what the server says each allows, and
    // nothing to change them with.
    for name in ["dbAdmin", "read", "readWrite"] {
        assert!(html.contains(&format!("<code>{name}</code>")), "{name}");
    }
    assert_eq!(
        html.matches("<span class=\"muted\">built-in</span>")
            .count(),
        3
    );
    assert!(unescape(&html).contains("<code>{\"db\":\"shop\",\"collection\":\"\"}</code>"));
    assert!(html.contains("<code class=\"action-pill\">listCollections</code>"));
    assert!(!hx_gets(&html).iter().any(|url| url.starts_with("/roles/")));
    assert!(html.contains("name=\"admin_token\" value=\"test-token\""));

    let created = app.handle(&form(
        "/roles?db=shop",
        &[
            ("name", "auditor"),
            (
                "privileges",
                "[{\"resource\": {\"db\": \"shop\", \"collection\": \"orders\"}, \
                 \"actions\": [\"find\", \"<b>act</b>\"]}]",
            ),
            (
                "roles",
                "[\"read\", {\"role\": \"dbAdmin\", \"db\": \"hr\"}]",
            ),
        ],
    ));
    assert_eq!(created.status, 303, "{}", created.body_text());
    let location = created.header("Location").unwrap().to_string();
    assert!(location.starts_with("/roles?db=shop&notice="), "{location}");
    assert_eq!(
        fake.ran("createRole"),
        [doc! {"createRole": "auditor",
        "privileges": [{"resource": {"db": "shop", "collection": "orders"},
                        "actions": ["find", "<b>act</b>"]}],
        "roles": ["read", {"role": "dbAdmin", "db": "hr"}]}]
    );
    let html = app.handle(&authed(&location)).body_text();
    assert!(html.contains("<div class=\"notice\">Created role auditor.</div>"));
    // The role someone made is first, marked, with what it allows.
    assert!(at(&html, "<code>auditor</code>") < at(&html, "<code>dbAdmin</code>"));
    assert_eq!(
        html.matches("<span class=\"badge\">custom</span>").count(),
        1
    );
    assert!(html.contains("<span class=\"badge\">read@shop</span>"));
    assert!(html.contains("<span class=\"badge\">dbAdmin@hr</span>"));
    assert!(unescape(&html).contains("<code>{\"db\":\"shop\",\"collection\":\"orders\"}</code>"));
    assert!(!html.contains("<b>act</b>"), "{html}");
    assert!(html.contains("<code class=\"action-pill\">&lt;b&gt;act&lt;&#x2f;b&gt;</code>"));
    assert_eq!(
        hx_gets(&html)
            .into_iter()
            .filter(|url| url.starts_with("/roles/"))
            .collect::<Vec<_>>(),
        [
            "/roles/shop/auditor/edit",
            "/roles/shop/auditor/drop-confirm"
        ]
    );
    // A role with nothing in it is the server's to allow, and it does.
    let bare = app.handle(&form("/roles?db=shop", &[("name", "bare")]));
    assert_eq!(bare.status, 303);
    assert_eq!(
        fake.ran("createRole")[1],
        doc! {"createRole": "bare", "privileges": [], "roles": []}
    );

    // Refused by the server, in its words, with what was typed.
    for (name, said) in [
        (
            "read",
            "Cannot create roles with the same name as a built-in role",
        ),
        ("auditor", "Role &quot;auditor@shop&quot; already exists"),
    ] {
        let refused = app.handle(&form(
            "/roles?db=shop",
            &[("name", name), ("roles", "[\"read\"]")],
        ));
        assert_eq!(refused.status, 400, "{name}");
        let html = refused.body_text();
        assert_chrome(&html);
        assert!(
            html.contains(&format!("<div class=\"error\">{said}</div>")),
            "{html}"
        );
        assert!(html.contains(&format!("name=\"name\" value=\"{name}\"")));
        assert!(html.contains("value=\"[&quot;read&quot;]\""));
    }
    // Mistyped: nothing is sent.
    let sent = fake.ran("createRole").len();
    for (fields, said) in [
        (vec![("name", "")], "Role name is required."),
        (
            vec![("name", "x"), ("privileges", "{}")],
            "Privileges must be a JSON array.",
        ),
        (
            vec![("name", "x"), ("roles", "[oops")],
            "Roles is not valid JSON",
        ),
    ] {
        let response = app.handle(&form("/roles?db=shop", &fields));
        assert_eq!(response.status, 400, "{said}");
        assert!(response.body_text().contains(said), "{said}");
    }
    assert_eq!(fake.ran("createRole").len(), sent);
}

#[test]
fn a_role_is_changed_and_dropped_and_a_hostile_name_is_text() {
    let fake = Fake::with(&[]);
    fake.roles.lock().unwrap().insert(
        ("shop".to_string(), HOSTILE_ROLE.to_string()),
        doc! {"privileges": [{"resource": {"db": "shop", "collection": "<b>c</b>"},
        "actions": ["find"]}], "roles": [{"role": "read", "db": "shop"}]},
    );
    let app = app(&fake);
    let page = app.handle(&authed("/roles?db=shop")).body_text();
    assert!(
        !page.contains("<img src=x") && !page.contains("<b>c</b>"),
        "{page}"
    );
    let controls: Vec<String> = hx_gets(&page)
        .into_iter()
        .filter(|url| url.starts_with("/roles/shop/"))
        .collect();
    assert_eq!(controls.len(), 2);
    for url in &controls {
        assert!(!url.contains(['\'', '"', '<', '>', ' ']), "{url}");
        assert_eq!(url.matches('/').count(), 4, "{url}");
    }

    // The editor holds the role's own privileges and roles, to replace.
    let editor = fragment(&app, &controls[0]);
    assert_eq!(editor.status, 200);
    assert_eq!(
        fake.ran("rolesInfo").last().unwrap(),
        &doc! {"rolesInfo": {"role": HOSTILE_ROLE, "db": "shop"}, "showPrivileges": true}
    );
    let html = editor.body_text();
    assert!(
        !html.contains("<img src=x") && !html.contains("<b>c</b>"),
        "{html}"
    );
    let privileges = unescape(between(
        &html,
        "name=\"privileges\" rows=\"8\">",
        "</textarea>",
    ));
    let typed: serde_json::Value = serde_json::from_str(&privileges).unwrap();
    assert_eq!(
        typed,
        serde_json::json!([{"resource": {"db": "shop", "collection": "<b>c</b>"},
                            "actions": ["find"]}])
    );
    let inherited = unescape(between(&html, "name=\"roles\" rows=\"4\">", "</textarea>"));
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&inherited).unwrap(),
        serde_json::json!([{"role": "read", "db": "shop"}])
    );
    let post = between(&html, "hx-post=\"", "\"").to_string();
    // Saved as it was shown, it is what it was.
    let before = fake.roles.lock().unwrap().clone();
    let same = app.handle(&htmx(
        "POST",
        &post,
        &[("privileges", &privileges), ("roles", &inherited)],
    ));
    assert_eq!(same.status, 200, "{}", same.body_text());
    assert_eq!(same.header("HX-Redirect"), Some(listing(&post).as_str()));
    assert_eq!(*fake.roles.lock().unwrap(), before);
    let changed = app.handle(&htmx(
        "POST",
        &post,
        &[
            (
                "privileges",
                "[{\"resource\": {\"cluster\": true}, \"actions\": [\"serverStatus\"]}]",
            ),
            ("roles", ""),
        ],
    ));
    assert_eq!(changed.status, 200, "{}", changed.body_text());
    assert_eq!(
        fake.ran("updateRole").last().unwrap(),
        &doc! {"updateRole": HOSTILE_ROLE,
        "privileges": [{"resource": {"cluster": true}, "actions": ["serverStatus"]}],
        "roles": []}
    );
    // Refused or mistyped: the editor again, with what was typed and why.
    for (privileges, said) in [
        (
            "[{\"actions\": [\"<u>find</u>\"]}]",
            "is missing but a required field",
        ),
        (
            "{\"not\": \"an array\"}",
            "Privileges must be a JSON array.",
        ),
    ] {
        let refused = app.handle(&htmx("POST", &post, &[("privileges", privileges)]));
        assert_eq!(refused.status, 400, "{said}");
        assert_eq!(refused.header("HX-Retarget"), Some("#modal"));
        assert_eq!(refused.header("HX-Redirect"), None);
        let html = refused.body_text();
        assert!(html.contains(said), "{html}");
        assert!(!html.contains("<u>find</u>"), "{html}");
        assert_eq!(
            unescape(between(
                &html,
                "name=\"privileges\" rows=\"8\">",
                "</textarea>"
            )),
            privileges
        );
    }
    assert_eq!(fragment(&app, "/roles/shop/nobody/edit").status, 404);

    // Dropped after its name is typed.
    let html = fragment(&app, &controls[1]).body_text();
    assert!(!html.contains("<img src=x"), "{html}");
    assert_eq!(
        unescape(between(&html, "data-confirm=\"", "\"")),
        HOSTILE_ROLE
    );
    assert!(html.contains("x-bind:disabled=\"confirm !== $root.dataset.confirm\""));
    for attribute in ["x-data=\"", "@click=\"", "x-init=\"", "x-bind:disabled=\""] {
        for expression in html.split(attribute).skip(1) {
            let expression = expression.split('"').next().unwrap();
            assert!(!expression.contains("alert"), "{expression}");
        }
    }
    let delete = between(&html, "hx-delete=\"", "\"").to_string();
    let dropped = app.handle(&htmx("DELETE", &delete, &[]));
    assert_eq!(dropped.status, 200, "{}", dropped.body_text());
    assert_eq!(
        dropped.header("HX-Redirect"),
        Some(listing(&delete).as_str())
    );
    assert_eq!(fake.ran("dropRole"), [doc! {"dropRole": HOSTILE_ROLE}]);
    assert!(fake.roles.lock().unwrap().is_empty());
    // A role that is not there, and one of the server's own: its words.
    for url in [delete.as_str(), "/roles/shop/read"] {
        let refused = app.handle(&htmx("DELETE", url, &[]));
        assert_eq!(refused.status, 400, "{url}");
        assert_eq!(refused.header("HX-Retarget"), Some("#modal"));
        assert!(refused.body_text().contains("not found"), "{url}");
    }
}

// ------------------------------------------- slice 8: maintenance, backup --

/// The commands of the maintenance and backup pages that were run, each
/// without what a connection adds to it.
fn maintenance_run(fake: &Fake) -> Vec<Document> {
    fake.seen
        .lock()
        .unwrap()
        .iter()
        .filter(|(name, _)| {
            name.starts_with("secantusAdmin.")
                || ["fsync", "validate", "compact", "drop", "dropDatabase"].contains(&name.as_str())
        })
        .map(|(_, command)| command.clone())
        .collect()
}

/// The notice the page at a reply's `Location` (or `HX-Redirect`) shows.
fn notice_after(app: &App, response: &Response, header: &str, page: &str) -> String {
    let location = response
        .header(header)
        .unwrap_or_else(|| panic!("no {header}: {}", response.body_text()))
        .to_string();
    assert!(
        location.starts_with(&format!("{page}?notice=")),
        "{location}"
    );
    assert!(
        location.is_ascii() && !location.contains([' ', '<', '>', '"', '\'', '\r', '\n']),
        "{location}"
    );
    let after = app.handle(&authed(&location));
    assert_eq!(after.status, 200);
    let html = after.body_text();
    assert_chrome(&html);
    unescape(between(&html, "<div class=\"notice\">", "</div>"))
}

fn errors_on(html: &str) -> Vec<String> {
    html.split("<div class=\"error\">")
        .skip(1)
        .map(|rest| unescape(rest.split("</div>").next().unwrap()))
        .collect()
}

/// What an `<input name=...>` of a page holds.
fn input_value(html: &str, name: &str) -> String {
    let field = between(html, &format!("name=\"{name}\""), ">");
    match field.split("value=\"").nth(1) {
        Some(rest) => unescape(rest.split('"').next().unwrap()),
        None => String::new(),
    }
}

#[test]
fn the_maintenance_page_offers_each_command_and_runs_none() {
    let fake = Fake::with(&[
        ("shop", "orders", numbered(2)),
        (HOSTILE_DB, "c", numbered(1)),
    ]);
    let app = app(&fake);
    let response = app.handle(&authed("/maintenance"));
    assert_eq!(response.status, 200);
    let html = response.body_text();
    assert_chrome(&html);
    assert!(html.contains("class=\"nav-current\">Maintenance</a>"));
    // Each plain form carries the token; each address is a POST's.
    for action in [
        "/maintenance/fsync",
        "/maintenance/prune-oplog",
        "/maintenance/prune-ttl",
        "/maintenance/validate",
    ] {
        let form = between(&html, &format!("action=\"{action}\""), "</form>");
        assert!(
            form.contains("name=\"admin_token\" value=\"test-token\""),
            "{action}"
        );
    }
    assert!(html.contains("formaction=\"/maintenance/compact\""));
    // The databases the server lists, each with its drop behind a modal;
    // a name that is markup is text, and one encoded segment of an address.
    assert_no_markup_from_names(&html);
    let gets = hx_gets(&html);
    assert_eq!(
        gets,
        [
            "/maintenance/databases/%3Cscript%3Ealert%28%27db%27%29%3C%2Fscript%3E/drop-confirm",
            "/maintenance/databases/shop/drop-confirm",
            "/maintenance/drop-collection",
        ]
    );
    assert!(!html.contains("hx-delete"));
    // Looking at the page runs nothing but the listing.
    let seen: Vec<String> = fake
        .seen
        .lock()
        .unwrap()
        .iter()
        .map(|s| s.0.clone())
        .collect();
    assert_eq!(seen, ["listDatabases"]);
}

#[test]
fn fsync_and_the_prunes_are_one_command_each_and_say_what_the_server_answered() {
    let fake = Fake::with(&[("shop", "orders", numbered(2))]);
    *fake.pruned.lock().unwrap() = (1, 12);
    let app = app(&fake);
    for (action, command, notice) in [
        (
            "fsync",
            doc! {"fsync": 1},
            "Checkpoint taken: fsync answered numFiles 1.",
        ),
        (
            "prune-oplog",
            doc! {"secantusAdmin.pruneOplog": 1},
            "Pruned 1 entry from the oplog.",
        ),
        (
            "prune-ttl",
            doc! {"secantusAdmin.pruneTtl": 1},
            "Deleted 12 expired documents.",
        ),
    ] {
        fake.seen.lock().unwrap().clear();
        let response = app.handle(&form(&format!("/maintenance/{action}"), &[]));
        assert_eq!(response.status, 303, "{action}: {}", response.body_text());
        assert_eq!(maintenance_run(&fake), [command], "{action}");
        assert_eq!(
            notice_after(&app, &response, "Location", "/maintenance"),
            notice,
            "{action}"
        );
    }
    // Refused: the server's words on the page, and nothing reported done.
    fake.fault(
        "secantusAdmin.pruneOplog",
        Fault::Refuse("the oplog is <busy> & 'locked'"),
    );
    let refused = app.handle(&form("/maintenance/prune-oplog", &[]));
    assert_eq!(refused.status, 400);
    let html = refused.body_text();
    assert_chrome(&html);
    assert_eq!(errors_on(&html), ["the oplog is <busy> & 'locked'"]);
    assert!(!html.contains("<busy>") && !html.contains("class=\"notice\""));
    assert_eq!(refused.header("Location"), None);
}

#[test]
fn validate_and_compact_show_the_servers_reply_for_the_collection_named() {
    let fake = Fake::with(&[
        ("shop", "orders", numbered(3)),
        ("shop", "broken", numbered(1)),
        (HOSTILE_DB, HOSTILE_COLL, numbered(1)),
    ]);
    let app = app(&fake);
    let valid = app.handle(&form(
        "/maintenance/validate",
        &[("db", "shop"), ("coll", "orders"), ("force", "true")],
    ));
    assert_eq!(valid.status, 200, "{}", valid.body_text());
    // `force` is compact's: validate is sent without it.
    assert_eq!(maintenance_run(&fake), [doc! {"validate": "orders"}]);
    let html = valid.body_text();
    assert_chrome(&html);
    assert!(html.contains("<span class=\"badge\">valid</span>"));
    let reply: serde_json::Value = serde_json::from_str(&unescape(between(
        &html,
        "<pre class=\"doc-body\" id=\"tool-result\">",
        "</pre>",
    )))
    .unwrap();
    assert_eq!(reply["valid"], true);
    assert_eq!(reply["ns"], "shop.orders");
    // Canonical Extended JSON: a number says its type.
    assert_eq!(reply["nrecords"]["$numberInt"], "3");
    // What was typed stays in the form.
    assert_eq!(input_value(&html, "db"), "shop");
    assert_eq!(input_value(&html, "coll"), "orders");

    // A collection the server finds fault with: its verdict, and what it
    // found as text.
    let broken = app
        .handle(&form(
            "/maintenance/validate",
            &[("db", "shop"), ("coll", "broken")],
        ))
        .body_text();
    assert!(broken.contains("<span class=\"badge badge-error\">not valid</span>"));
    assert!(!broken.contains("<b>an error"));
    assert!(unescape(&broken).contains("<b>an error the server found</b>"));

    // Refused by the server, in its words; the names as typed, as text.
    let missing = app.handle(&form(
        "/maintenance/validate",
        &[("db", HOSTILE_DB), ("coll", "<i>nope</i>")],
    ));
    assert_eq!(missing.status, 400);
    let html = missing.body_text();
    assert_eq!(
        errors_on(&html),
        [format!(
            "Collection '{HOSTILE_DB}.<i>nope</i>' does not exist to validate."
        )]
    );
    assert!(!html.contains("<i>nope</i>") && !html.contains("id=\"tool-result\""));
    assert_no_markup_from_names(&html);
    assert_eq!(input_value(&html, "db"), HOSTILE_DB);
    assert_eq!(input_value(&html, "coll"), "<i>nope</i>");

    // A hostile namespace that exists: its reply is text too.
    let hostile = app.handle(&form(
        "/maintenance/validate",
        &[("db", HOSTILE_DB), ("coll", HOSTILE_COLL)],
    ));
    assert_eq!(hostile.status, 200);
    assert_no_markup_from_names(&hostile.body_text());
    assert_eq!(
        fake.ran("validate").last().unwrap().get_str("validate"),
        Ok(HOSTILE_COLL)
    );

    // Compact: this server is a replica-set primary, which refuses without
    // `force`, as mongod's does. The box sends it.
    fake.seen.lock().unwrap().clear();
    let refused = app.handle(&form(
        "/maintenance/compact",
        &[("db", "shop"), ("coll", "orders")],
    ));
    assert_eq!(refused.status, 400);
    let html = refused.body_text();
    assert!(
        errors_on(&html)[0].starts_with("will not run compact on an active replica set primary")
    );
    assert!(!html.contains("name=\"force\" value=\"true\" checked"));
    let forced = app.handle(&form(
        "/maintenance/compact",
        &[("db", "shop"), ("coll", "orders"), ("force", "true")],
    ));
    assert_eq!(forced.status, 200);
    let html = forced.body_text();
    assert!(html.contains("name=\"force\" value=\"true\" checked"));
    assert!(html.contains("<code>compact</code> of <code>shop.orders</code>"));
    assert!(!html.contains(">valid</span>"));
    let reply: serde_json::Value = serde_json::from_str(&unescape(between(
        &html,
        "<pre class=\"doc-body\" id=\"tool-result\">",
        "</pre>",
    )))
    .unwrap();
    assert_eq!(reply["bytesFreed"]["$numberLong"], "4096");
    assert_eq!(
        maintenance_run(&fake),
        [
            doc! {"compact": "orders"},
            doc! {"compact": "orders", "force": true}
        ]
    );

    // Nothing named: said by the page, and nothing is sent.
    fake.seen.lock().unwrap().clear();
    for fields in [
        vec![("db", "shop")],
        vec![("coll", "orders")],
        vec![("db", ""), ("coll", "")],
    ] {
        for tool in ["validate", "compact"] {
            let response = app.handle(&form(&format!("/maintenance/{tool}"), &fields));
            assert_eq!(response.status, 400);
            assert_eq!(
                errors_on(&response.body_text()),
                ["A database and a collection are required."]
            );
        }
    }
    assert!(maintenance_run(&fake).is_empty());
}

#[test]
fn a_database_is_dropped_behind_its_typed_name() {
    let fake = Fake::with(&[
        ("shop", "orders", numbered(2)),
        ("shop", "items", numbered(1)),
        ("hr", "people", numbered(1)),
        (HOSTILE_DB, HOSTILE_COLL, numbered(1)),
    ]);
    let app = app(&fake);
    let page = app.handle(&authed("/maintenance")).body_text();
    let confirm = hx_gets(&page)
        .into_iter()
        .find(|url| url.contains("%3Cscript"))
        .unwrap();
    let modal = fragment(&app, &confirm);
    assert_eq!(modal.status, 200);
    let html = modal.body_text();
    assert_no_markup_from_names(&html);
    assert!(!html.contains("<aside"));
    // What must be typed is data, never part of a script expression.
    assert_eq!(
        unescape(between(&html, "data-confirm=\"", "\"")),
        HOSTILE_DB
    );
    assert!(html.contains("x-bind:disabled=\"confirm !== $root.dataset.confirm\""));
    for expression in html
        .split("x-data=\"")
        .skip(1)
        .chain(html.split("hx-on::after-request=\"").skip(1))
    {
        let expression = expression.split('"').next().unwrap();
        assert!(!expression.contains("alert"), "{expression}");
    }
    // The modal itself runs nothing.
    assert!(maintenance_run(&fake).is_empty());
    let delete = between(&html, "hx-delete=\"", "\"").to_string();
    assert_eq!(
        delete,
        "/maintenance/databases/%3Cscript%3Ealert%28%27db%27%29%3C%2Fscript%3E"
    );
    let dropped = app.handle(&htmx("DELETE", &delete, &[]));
    assert_eq!(dropped.status, 200, "{}", dropped.body_text());
    assert_eq!(dropped.body_text(), "");
    assert_eq!(dropped.header("HX-Refresh"), None);
    assert_eq!(
        notice_after(&app, &dropped, "HX-Redirect", "/maintenance"),
        format!("dropDatabase run on {HOSTILE_DB}: the server answered ok.")
    );
    assert_eq!(maintenance_run(&fake), [doc! {"dropDatabase": 1}]);
    let left: Vec<String> = fake
        .data
        .lock()
        .unwrap()
        .keys()
        .map(|k| k.0.clone())
        .collect();
    assert_eq!(left, ["hr", "shop", "shop"]);

    // Refused by the server: its words, in the modal, and no redirect.
    let refused = app.handle(&htmx("DELETE", "/maintenance/databases/admin", &[]));
    assert_eq!(refused.status, 400);
    assert_eq!(refused.header("HX-Retarget"), Some("#modal"));
    assert_eq!(refused.header("HX-Redirect"), None);
    assert_eq!(
        errors_on(&refused.body_text()),
        ["Dropping the 'admin' database is prohibited."]
    );
    // A name with a slash in it is one segment, decoded once.
    let slashed = app.handle(&htmx("DELETE", "/maintenance/databases/a%2Fb%252F", &[]));
    assert_eq!(slashed.status, 200);
    assert_eq!(
        notice_after(&app, &slashed, "HX-Redirect", "/maintenance"),
        "dropDatabase run on a/b%2F: the server answered ok."
    );
}

#[test]
fn a_collection_is_dropped_behind_its_typed_namespace() {
    let fake = Fake::with(&[
        ("shop", "orders", numbered(2)),
        ("shop", "items", numbered(1)),
        (HOSTILE_DB, HOSTILE_COLL, numbered(1)),
    ]);
    let app = app(&fake);
    let enc = |text: &str| {
        percent_encoding::utf8_percent_encode(text, percent_encoding::NON_ALPHANUMERIC).to_string()
    };
    // The form asks for the modal with the two names as its query.
    let modal = fragment(
        &app,
        &format!(
            "/maintenance/drop-collection?db={}&coll={}",
            enc(HOSTILE_DB),
            enc(HOSTILE_COLL)
        ),
    );
    assert_eq!(modal.status, 200);
    let html = modal.body_text();
    assert_no_markup_from_names(&html);
    assert_eq!(
        unescape(between(&html, "data-confirm=\"", "\"")),
        format!("{HOSTILE_DB}.{HOSTILE_COLL}")
    );
    assert!(html.contains("x-bind:disabled=\"confirm !== $root.dataset.confirm\""));
    let delete = between(&html, "hx-delete=\"", "\"").to_string();
    assert!(
        delete.starts_with("/maintenance/collections/%3Cscript")
            && delete.matches('/').count() == 4,
        "{delete}"
    );
    assert!(maintenance_run(&fake).is_empty());
    let dropped = app.handle(&htmx("DELETE", &delete, &[]));
    assert_eq!(dropped.status, 200, "{}", dropped.body_text());
    assert_eq!(dropped.header("HX-Refresh"), None);
    assert_eq!(
        notice_after(&app, &dropped, "HX-Redirect", "/maintenance"),
        format!("Dropped collection {HOSTILE_DB}.{HOSTILE_COLL}.")
    );
    assert_eq!(maintenance_run(&fake), [doc! {"drop": HOSTILE_COLL}]);
    assert_eq!(fake.data.lock().unwrap().len(), 2);
    // The same again: the server answers ok for a collection that is not
    // there, and the page says that nothing was dropped.
    let again = app.handle(&htmx("DELETE", &delete, &[]));
    assert_eq!(
        notice_after(&app, &again, "HX-Redirect", "/maintenance"),
        format!(
            "There was no collection {HOSTILE_DB}.{HOSTILE_COLL} to drop: the server dropped nothing."
        )
    );
    assert_eq!(fake.data.lock().unwrap().len(), 2);

    // A modal asked for without a name is an error modal, and a drop the
    // server refuses is one too.
    for url in [
        "/maintenance/drop-collection",
        "/maintenance/drop-collection?db=shop",
        "/maintenance/drop-collection?db=&coll=orders",
    ] {
        let response = fragment(&app, url);
        assert_eq!(response.status, 400, "{url}");
        assert_eq!(response.header("HX-Retarget"), Some("#modal"), "{url}");
        assert!(response
            .body_text()
            .contains("A database and a collection are required."));
    }
    fake.fault("drop", Fault::Refuse("can't drop <that> collection"));
    let refused = app.handle(&htmx("DELETE", "/maintenance/collections/shop/orders", &[]));
    assert_eq!(refused.status, 400);
    assert_eq!(refused.header("HX-Retarget"), Some("#modal"));
    assert_eq!(refused.header("HX-Redirect"), None);
    assert_eq!(
        errors_on(&refused.body_text()),
        ["can't drop <that> collection"]
    );
    assert_eq!(stored(&fake, "shop", "orders").len(), 2);
}

#[test]
fn the_backup_page_asks_the_server_nothing_and_says_whose_paths_these_are() {
    let fake = Fake::with(&[("shop", "orders", numbered(2))]);
    let app = app(&fake);
    let response = app.handle(&authed("/backup"));
    assert_eq!(response.status, 200);
    let html = response.body_text();
    assert_chrome(&html);
    assert!(html.contains("class=\"nav-current\">Backup</a>"));
    assert!(fake.seen.lock().unwrap().is_empty());
    assert!(html.contains(
        "on the machine the server runs\n  on</strong>, not on the one this browser is on"
    ));
    for action in [
        "/backup/archive",
        "/backup/restore-archive",
        "/backup/base-snapshot",
    ] {
        let form = between(&html, &format!("action=\"{action}\""), "</form>");
        assert!(
            form.contains("name=\"admin_token\" value=\"test-token\""),
            "{action}"
        );
        assert!(html.contains(&format!("method=\"post\" action=\"{action}\"")));
    }
    // A restore to a point in time is not a button: the page says what is
    // run instead, and offers nothing that would pretend to.
    let pitr = between(&html, "id=\"pitr-restore\"", "</div>");
    assert!(pitr.contains("secantusd-mdb restore --source SOURCE --target-dir NEW_DIRECTORY"));
    assert!(!pitr.contains("<form") && !pitr.contains("<button"));
    assert!(!html.contains("restoreToTimestamp") && !html.contains("mongodump"));
    // No field is filled with a path of the console's own invention.
    for name in [
        "output_path",
        "archive_path",
        "target_dir",
        "archive_dir",
        "confirm_target",
    ] {
        assert_eq!(input_value(&html, name), "", "{name}");
    }
}

/// A path nobody should have typed: every character in it is passed on.
const HOSTILE_PATH: &str = " ../..\\C:/back ups/<img src=x onerror=alert(1)>'\"&;$(id)`x`.tar.gz ";

#[test]
fn a_backup_archive_is_the_servers_command_with_the_path_as_typed() {
    let fake = Fake::with(&[("shop", "orders", numbered(2))]);
    let app = app(&fake);
    let written = app.handle(&form("/backup/archive", &[("output_path", HOSTILE_PATH)]));
    assert_eq!(written.status, 303, "{}", written.body_text());
    // The command and nothing else: no path is looked at before or after.
    let seen: Vec<Document> = fake
        .seen
        .lock()
        .unwrap()
        .iter()
        .map(|s| s.1.clone())
        .collect();
    assert_eq!(
        seen,
        [doc! {"secantusAdmin.backupArchive": 1, "outputPath": HOSTILE_PATH}]
    );
    let location = written.header("Location").unwrap().to_string();
    let after = app.handle(&authed(&location)).body_text();
    assert!(!after.contains("<img src=x"));
    assert_eq!(
        notice_after(&app, &written, "Location", "/backup"),
        format!("Backup archive written to {HOSTILE_PATH} (2.0 KB, 2048 bytes).")
    );

    // Refused: the server's words, and the path still in its field.
    let refused = app.handle(&form(
        "/backup/archive",
        &[("output_path", "/no-such-dir/<b>x</b>.tar.gz")],
    ));
    assert_eq!(refused.status, 400);
    let html = refused.body_text();
    assert_chrome(&html);
    assert_eq!(
        errors_on(&html),
        ["create_archive: No such file or directory (os error 2)"]
    );
    assert!(!html.contains("<b>x</b>") && !html.contains("class=\"notice\""));
    assert_eq!(
        input_value(&html, "output_path"),
        "/no-such-dir/<b>x</b>.tar.gz"
    );
    // No path: the server says what it needs.
    let empty = app.handle(&form("/backup/archive", &[]));
    assert_eq!(empty.status, 400);
    assert_eq!(
        errors_on(&empty.body_text()),
        ["secantusAdmin.backupArchive requires outputPath: <string>"]
    );
    // Longer than any path: refused by the console, and nothing is sent.
    fake.seen.lock().unwrap().clear();
    let long = "p".repeat(4097);
    let too_long = app.handle(&form("/backup/archive", &[("output_path", &long)]));
    assert_eq!(too_long.status, 400);
    assert_eq!(
        errors_on(&too_long.body_text()),
        ["The archive's path is longer than 4096 bytes."]
    );
    assert!(fake.seen.lock().unwrap().is_empty());
}

#[test]
fn an_archive_is_extracted_where_the_form_says_and_over_files_only_when_asked_twice() {
    let fake = Fake::with(&[("shop", "orders", numbered(2))]);
    let app = app(&fake);
    let archive = "/backups/a b.tar.gz";
    let target = "/restore/<b>new</b> 'dir'";
    // No such archive: the server's words, and what was typed.
    let missing = app.handle(&form(
        "/backup/restore-archive",
        &[("archive_path", archive), ("target_dir", target)],
    ));
    assert_eq!(missing.status, 400);
    let html = missing.body_text();
    assert_eq!(
        errors_on(&html),
        [format!("restoreArchive: archive not found: {archive}")]
    );
    assert!(!html.contains("<b>new</b>"));
    assert_eq!(input_value(&html, "archive_path"), archive);
    assert_eq!(input_value(&html, "target_dir"), target);
    assert_eq!(input_value(&html, "confirm_target"), "");

    assert_eq!(
        app.handle(&form("/backup/archive", &[("output_path", archive)]))
            .status,
        303
    );
    fake.seen.lock().unwrap().clear();
    let extracted = app.handle(&form(
        "/backup/restore-archive",
        &[("archive_path", archive), ("target_dir", target)],
    ));
    assert_eq!(extracted.status, 303, "{}", extracted.body_text());
    assert_eq!(
        maintenance_run(&fake),
        [doc! {
            "secantusAdmin.restoreArchive": 1,
            "archivePath": archive,
            "targetDir": target,
            "allowExisting": false,
        }]
    );
    assert_eq!(
        notice_after(&app, &extracted, "Location", "/backup"),
        format!(
            "Extracted 7 files from {archive} into {target}. This server is unchanged: to serve \
             what was extracted, start a server with --storage-path set to that directory."
        )
    );
    // The directory is no longer empty: the server refuses.
    let again = app.handle(&form(
        "/backup/restore-archive",
        &[("archive_path", archive), ("target_dir", target)],
    ));
    assert_eq!(again.status, 400);
    assert_eq!(
        errors_on(&again.body_text()),
        [format!(
            "restoreArchive: target directory is not empty (pass allowExisting=true to overlay): \
             {target}"
        )]
    );

    // Over what is there: only with the box and the directory typed a
    // second time, exactly. Otherwise nothing is sent.
    fake.seen.lock().unwrap().clear();
    for confirm in ["", "/restore/<b>new</b> 'dir' ", "/restore"] {
        let unconfirmed = app.handle(&form(
            "/backup/restore-archive",
            &[
                ("archive_path", archive),
                ("target_dir", target),
                ("allow_existing", "true"),
                ("confirm_target", confirm),
            ],
        ));
        assert_eq!(unconfirmed.status, 400, "{confirm:?}");
        let html = unconfirmed.body_text();
        assert!(errors_on(&html)[0].starts_with("To extract over a directory that is not empty"));
        assert!(html.contains("name=\"allow_existing\" value=\"true\" checked"));
        assert_eq!(input_value(&html, "confirm_target"), "");
    }
    assert!(maintenance_run(&fake).is_empty());
    // The second typing without the box is not asked for and changes
    // nothing: the server still refuses.
    let no_box = app.handle(&form(
        "/backup/restore-archive",
        &[
            ("archive_path", archive),
            ("target_dir", target),
            ("confirm_target", target),
        ],
    ));
    assert_eq!(no_box.status, 400);
    assert_eq!(
        maintenance_run(&fake)[0].get_bool("allowExisting"),
        Ok(false)
    );
    let over = app.handle(&form(
        "/backup/restore-archive",
        &[
            ("archive_path", archive),
            ("target_dir", target),
            ("allow_existing", "true"),
            ("confirm_target", target),
        ],
    ));
    assert_eq!(over.status, 303, "{}", over.body_text());
    assert_eq!(
        maintenance_run(&fake)[1],
        doc! {
            "secantusAdmin.restoreArchive": 1,
            "archivePath": archive,
            "targetDir": target,
            "allowExisting": true,
        }
    );
}

#[test]
fn a_base_snapshot_is_taken_into_the_directory_named() {
    let fake = Fake::with(&[("shop", "orders", numbered(2))]);
    let app = app(&fake);
    let dir = "/pitr/<i>archive</i>";
    let taken = app.handle(&form("/backup/base-snapshot", &[("archive_dir", dir)]));
    assert_eq!(taken.status, 303, "{}", taken.body_text());
    assert_eq!(
        maintenance_run(&fake),
        [doc! {"secantusAdmin.archiveBaseSnapshot": 1, "archiveDir": dir}]
    );
    assert_eq!(
        notice_after(&app, &taken, "Location", "/backup"),
        format!(
            "Base snapshot written to {dir}/base-00000000000000000042.tar.gz (1.0 KB, 1024 bytes)."
        )
    );
    let empty = app.handle(&form("/backup/base-snapshot", &[("archive_dir", "")]));
    assert_eq!(empty.status, 400);
    assert_eq!(
        errors_on(&empty.body_text()),
        ["secantusAdmin.archiveBaseSnapshot requires archiveDir: <string>"]
    );
    fake.fault(
        "secantusAdmin.archiveBaseSnapshot",
        Fault::Refuse("archive_base_snapshot: <denied>"),
    );
    let refused = app.handle(&form("/backup/base-snapshot", &[("archive_dir", dir)]));
    assert_eq!(refused.status, 400);
    let html = refused.body_text();
    assert_eq!(errors_on(&html), ["archive_base_snapshot: <denied>"]);
    assert!(!html.contains("<i>archive</i>") && !html.contains("<denied>"));
    assert_eq!(input_value(&html, "archive_dir"), dir);
}

/// Wait until the fake's slow command has started waiting.
fn wait_until_held(fake: &Fake) {
    let (state, changed) = &fake.hold;
    let mut state = state.lock().unwrap();
    while !state.0 {
        state = changed.wait(state).unwrap();
    }
}

fn let_go(fake: &Fake) {
    let (state, changed) = &fake.hold;
    *state.lock().unwrap() = (false, true);
    changed.notify_all();
}

#[test]
fn a_command_that_takes_long_holds_up_none_of_its_sessions_other_pages() {
    for (url, fields, command) in [
        (
            "/backup/archive",
            vec![("output_path", "/backups/slow.tar.gz")],
            "secantusAdmin.backupArchive",
        ),
        (
            "/backup/base-snapshot",
            vec![("archive_dir", "/pitr")],
            "secantusAdmin.archiveBaseSnapshot",
        ),
        (
            "/maintenance/validate",
            vec![("db", "shop"), ("coll", "orders")],
            "validate",
        ),
        (
            "/maintenance/compact",
            vec![("db", "shop"), ("coll", "orders"), ("force", "true")],
            "compact",
        ),
        ("/maintenance/fsync", vec![], "fsync"),
        ("/maintenance/prune-ttl", vec![], "secantusAdmin.pruneTtl"),
    ] {
        // With access control: one session, whose pages take turns on one
        // connection. The slow command must not have that connection.
        let fake = shop_and_hr();
        let app = Arc::new(app(&fake));
        let root = log_in(&app, "root", "root-pw");
        let cookies = format!("{TOKEN_COOKIE}; {SESSION}={root}");
        *fake.slow.lock().unwrap() = Some(command.to_string());
        let slow = {
            let (app, cookies, fields) = (app.clone(), cookies.clone(), fields.clone());
            std::thread::spawn(move || {
                app.handle(&form(url, &fields).with_header("Cookie", &cookies))
            })
        };
        wait_until_held(&fake);
        // The same session's pages answer meanwhile. Asked from a thread
        // of their own, so that a console that waited would fail here and
        // not hang the test.
        let (tell, told) = std::sync::mpsc::channel();
        let others = {
            let (app, root) = (app.clone(), root.clone());
            std::thread::spawn(move || {
                for page in [
                    "/db",
                    "/db/shop/orders",
                    "/maintenance",
                    "/backup",
                    "/users",
                ] {
                    tell.send((page, app.handle(&visit(page, &root)).status))
                        .unwrap();
                }
            })
        };
        for _ in 0..5 {
            let (page, status) = told
                .recv_timeout(Duration::from_secs(20))
                .unwrap_or_else(|_| panic!("{command}: the session's pages waited for it"));
            assert_eq!(status, 200, "{command}: {page}");
        }
        others.join().unwrap();
        assert!(!slow.is_finished(), "{command}");
        let_go(&fake);
        let response = slow.join().unwrap();
        assert!(
            response.status == 303 || response.status == 200,
            "{command}: {}",
            response.body_text()
        );
        // It ran as the session's user, on a connection of that user's.
        assert_eq!(fake.ran(command).len(), 1, "{command}");
    }
}

#[test]
fn with_access_control_maintenance_and_backup_are_the_users_own_commands() {
    let fake = shop_and_hr();
    let app = app(&fake);
    // No session: the login, whatever the token.
    for url in [
        "/maintenance",
        "/backup",
        "/maintenance/databases/shop/drop-confirm",
    ] {
        let response = app.handle(&authed(url).with_header("Cookie", TOKEN_COOKIE));
        assert_eq!(response.status, 303, "{url}");
        assert_eq!(response.header("Location"), Some("/login"), "{url}");
    }
    let reader = log_in(&app, "reader", "reader-pw");
    let cookies = format!("{TOKEN_COOKIE}; {SESSION}={reader}");
    // The pages themselves: the maintenance page lists the databases the
    // server lists for this user, and the backup page asks nothing.
    let page = app.handle(&visit("/maintenance", &reader));
    assert_eq!(page.status, 200);
    let html = page.body_text();
    assert!(html.contains("reader@admin"));
    assert_eq!(
        hx_gets(&html),
        [
            "/maintenance/databases/shop/drop-confirm",
            "/maintenance/drop-collection"
        ]
    );
    let backup = app.handle(&visit("/backup", &reader));
    assert_eq!(backup.status, 200);
    assert!(backup.body_text().contains("(<code>reader@admin</code>)"));

    // Each thing `reader` may not do is the server's refusal, with a 403,
    // on the page it was asked from, with what was typed still there.
    let before = maintenance_run(&fake).len();
    let refused = app.handle(
        &form(
            "/backup/archive",
            &[("output_path", "/backups/<b>mine</b>.tar.gz")],
        )
        .with_header("Cookie", &cookies),
    );
    assert_eq!(refused.status, 403);
    let html = refused.body_text();
    assert_chrome(&html);
    assert_eq!(
        errors_on(&html),
        ["not authorized on admin to execute command { secantusAdmin.backupArchive: 1 }"]
    );
    assert_eq!(
        input_value(&html, "output_path"),
        "/backups/<b>mine</b>.tar.gz"
    );
    assert!(!html.contains("<b>mine</b>"));
    let refused = app.handle(
        &form(
            "/maintenance/validate",
            &[("db", "shop"), ("coll", "orders")],
        )
        .with_header("Cookie", &cookies),
    );
    assert_eq!(refused.status, 403);
    assert_eq!(
        errors_on(&refused.body_text()),
        ["not authorized on shop to execute command { validate: 1 }"]
    );
    let refused = app.handle(
        &htmx("DELETE", "/maintenance/databases/shop", &[]).with_header("Cookie", &cookies),
    );
    assert_eq!(refused.status, 403);
    assert_eq!(refused.header("HX-Retarget"), Some("#modal"));
    assert_eq!(refused.header("HX-Redirect"), None);
    assert_eq!(stored(&fake, "shop", "orders").len(), 3);
    // The server was asked each time, as `reader`: the console decided
    // nothing itself.
    assert_eq!(maintenance_run(&fake).len(), before + 3);
    assert!(fake.files.lock().unwrap().is_empty());

    // `root` may.
    let root = log_in(&app, "root", "root-pw");
    let cookies = format!("{TOKEN_COOKIE}; {SESSION}={root}");
    let written = app.handle(
        &form(
            "/backup/archive",
            &[("output_path", "/backups/root.tar.gz")],
        )
        .with_header("Cookie", &cookies),
    );
    assert_eq!(written.status, 303, "{}", written.body_text());
    assert_eq!(
        fake.files.lock().unwrap().keys().collect::<Vec<_>>(),
        ["/backups/root.tar.gz"]
    );
    let dropped = app.handle(
        &htmx("DELETE", "/maintenance/collections/shop/orders", &[])
            .with_header("Cookie", &cookies),
    );
    assert_eq!(dropped.status, 200);
    assert!(dropped
        .header("HX-Redirect")
        .unwrap()
        .starts_with("/maintenance?notice=Dropped"));
    assert!(stored(&fake, "shop", "orders").is_empty());
}

// --------------------------------------------- slice 9: schema, geo plot --

/// The rows of the schema page: a path as its steps joined by ` > ` (a
/// step that is not a field's name between stars), its presence, and its
/// types as the badges say them.
fn schema_rows(html: &str) -> Vec<(String, String, Vec<String>)> {
    html.split("<td class=\"schema-path\">")
        .skip(1)
        .map(|row| {
            let (path, rest) = row.split_once("</td>").unwrap();
            let steps: Vec<String> = path
                .split("<span class=\"sep\">›</span>")
                .map(|step| {
                    let text = step.rsplit_once("</").unwrap().0;
                    let text = text.rsplit_once('>').unwrap().1;
                    if step.contains("schema-element") {
                        format!("*{text}*")
                    } else {
                        unescape(text)
                    }
                })
                .collect();
            let (presence, rest) = rest.split_once("<br>").unwrap();
            let presence = presence.rsplit_once('>').unwrap().1.to_string();
            let types = rest
                .split_once("</tr>")
                .unwrap()
                .0
                .split("data-type=\"")
                .skip(1)
                .map(|badge| {
                    let (name, rest) = badge.split_once("\">").unwrap();
                    let shown = rest.split_once("</span>").unwrap().0;
                    assert!(shown.starts_with(&format!("{name} (")), "{shown}");
                    shown.to_string()
                })
                .collect();
            (steps.join(" > "), presence, types)
        })
        .collect()
}

/// What the sample of a page asked the server, and that it left no cursor.
fn sample_run(fake: &Fake) -> Document {
    let mut ran = fake.ran("aggregate");
    assert_eq!(ran.len(), 1, "{ran:?}");
    assert!(
        fake.cursors.lock().unwrap().is_empty(),
        "a sample left a cursor open"
    );
    ran.remove(0)
}

/// A page of a fake, where a test's `app` is already a value.
/// A server that accepts a `shutdown` closes the connection in place of
/// replying, as mongod does. The query page reads that as the command
/// working: an ordinary page with a notice and no reply. The same silence
/// after any other command, or any other failure of a `shutdown`, is the
/// error page.
#[test]
fn a_shutdown_answered_by_a_closed_connection_is_a_notice_and_not_an_error() {
    const CLOSED: &str = "the server closed the connection without a reply: eof";
    assert!(CLOSED.starts_with(secantus_admin::UNANSWERED));
    let shutdown = [("db", "admin"), ("command", r#"{"shutdown": 1}"#)];

    let fake = Fake::with(&[]);
    fake.fault("shutdown", Fault::Unreachable(CLOSED));
    let response = app(&fake).handle(&form("/query/runCommand", &shutdown));
    assert_eq!(response.status, 200);
    let html = response.body_text();
    assert_chrome(&html);
    assert!(html.contains(
        "The server closed the connection without a reply, as it does when it accepts a \
         shutdown: it is stopping."
    ));
    assert!(!html.contains("id=\"query-results\""));

    // Lost some other way: not a shutdown's answer.
    let fake = Fake::with(&[]);
    fake.fault(
        "shutdown",
        Fault::Unreachable("the connection to the server was lost: reset"),
    );
    assert_eq!(
        app(&fake)
            .handle(&form("/query/runCommand", &shutdown))
            .status,
        500
    );
    // And silence after another command is a fault.
    let fake = Fake::with(&[]);
    fake.fault("ping", Fault::Unreachable(CLOSED));
    let ping = [("db", "admin"), ("command", r#"{"ping": 1}"#)];
    assert_eq!(
        app(&fake).handle(&form("/query/runCommand", &ping)).status,
        500
    );
}

fn page_of(fake: &Arc<Fake>, url: &str) -> Response {
    app(fake).handle(&authed(url))
}

fn encoded(text: &str) -> String {
    percent_encoding::utf8_percent_encode(text, percent_encoding::NON_ALPHANUMERIC).to_string()
}

#[test]
fn the_collection_page_links_its_schema_and_its_geo_plot() {
    let fake = Fake::with(&[(HOSTILE_DB, HOSTILE_COLL, numbered(1))]);
    let app = app(&fake);
    let base = format!("/db/{}/{}", encoded(HOSTILE_DB), encoded(HOSTILE_COLL));
    let html = app.handle(&authed(&base)).body_text();
    assert!(!html.contains("btn-disabled"));
    for page in ["schema", "geo"] {
        let link = html
            .split("href=\"")
            .skip(1)
            .map(|rest| rest.split('"').next().unwrap())
            .find(|link| link.ends_with(&format!("/{page}")))
            .unwrap_or_else(|| panic!("no link to {page}"));
        let response = app.handle(&authed(link));
        assert_eq!(response.status, 200, "{link}");
        let html = response.body_text();
        assert_chrome(&html);
        assert_no_markup_from_names(&html);
    }
    // Each asked about the collection of that name, as it is stored.
    assert_eq!(
        fake.ran("aggregate")[0].get_str("aggregate"),
        Ok(HOSTILE_COLL)
    );
    assert_eq!(
        fake.ran("listIndexes")[0].get_str("listIndexes"),
        Ok(HOSTILE_COLL)
    );
}

#[test]
fn the_schema_page_shows_each_path_with_its_bson_types() {
    let fake = Fake::with(&[(
        "shop",
        "orders",
        vec![
            doc! {"_id": 1_i32, "n": 1_i32, "tags": ["a", "b"], "at": {"city": "x", "zip": 1_i32}},
            doc! {"_id": 2_i32, "n": 2_i64, "tags": [], "at": {"city": Bson::Null}},
            doc! {"_id": 3_i32, "n": 2.5,
            "lines": [{"sku": "a", "qty": 1_i32}, {"sku": "b", "qty": 2_i64}]},
            doc! {"_id": 4_i32, "n": Bson::Decimal128("9.99".parse().unwrap()), "tags": "one"},
            doc! {"_id": bson::oid::ObjectId::new(), "n": 3_i32},
        ],
    )]);
    let app = app(&fake);
    let response = app.handle(&authed("/db/shop/orders/schema"));
    assert_eq!(response.status, 200);
    let html = response.body_text();
    assert_chrome(&html);
    assert_eq!(
        sample_run(&fake),
        doc! {"aggregate": "orders", "pipeline": [{"$sample": {"size": 100_i64}}],
        "cursor": {"batchSize": 50}, "maxTimeMS": 30_000_i64}
    );
    // Nothing but the sample and its batches was asked of the server.
    let names: Vec<String> = fake
        .seen
        .lock()
        .unwrap()
        .iter()
        .map(|s| s.0.clone())
        .collect();
    assert_eq!(names, ["aggregate", "getMore"]);
    let row = |path: &str, presence: &str, types: &[&str]| {
        (
            path.to_string(),
            presence.to_string(),
            types.iter().map(|t| t.to_string()).collect::<Vec<_>>(),
        )
    };
    assert_eq!(
        schema_rows(&html),
        [
            row("_id", "100%", &["int (4)", "objectId (1)"]),
            row("at", "40%", &["object (2)"]),
            row("at > city", "40%", &["null (1)", "string (1)"]),
            row("at > zip", "20%", &["int (1)"]),
            row("lines", "20%", &["array (1)"]),
            row("lines > *[ ]*", "20%", &["object (2)"]),
            row("lines > *[ ]* > qty", "20%", &["int (1)", "long (1)"]),
            row("lines > *[ ]* > sku", "20%", &["string (2)"]),
            // Four numeric types, each by its own name.
            row(
                "n",
                "100%",
                &["int (2)", "decimal (1)", "double (1)", "long (1)"]
            ),
            row("tags", "60%", &["array (2)", "string (1)"]),
            row("tags > *[ ]*", "20%", &["string (2)"]),
        ]
    );
    assert!(
        html.contains("<strong>5</strong> sampled, 27 values walked."),
        "{html}"
    );
    assert!(!html.contains("schema-limit"));
    // The size is one of the list; anything else is the default.
    assert!(html.contains("<option value=\"100\" selected>"));
    for (asked, size) in [
        ("500", 500_i64),
        ("1000", 1000),
        ("7", 100),
        ("1e3", 100),
        ("", 100),
    ] {
        fake.seen.lock().unwrap().clear();
        let html = app
            .handle(&authed(&format!("/db/shop/orders/schema?size={asked}")))
            .body_text();
        assert!(
            html.contains(&format!("<option value=\"{size}\" selected>")),
            "{asked}"
        );
        let sample = sample_run(&fake);
        let stage = sample.get_array("pipeline").unwrap()[0]
            .as_document()
            .unwrap();
        assert_eq!(stage, &doc! {"$sample": {"size": size}}, "{asked}");
    }
}

#[test]
fn a_field_name_on_the_schema_page_is_text_whatever_it_is() {
    let markup = "<img src=x onerror=alert(1)>";
    let long = "long-".repeat(60);
    let too_long = "x".repeat(513);
    let mut hostile = doc! {"_id": 1_i32, "a.b": 1_i32, "a": {"b": "x"}, "$where": 1_i32, "": 1.5};
    hostile.insert(markup, doc! {"</td><script>alert(2)</script>": [1_i32]});
    hostile.insert(long.clone(), true);
    hostile.insert(too_long.clone(), doc! {"under": 1_i32});
    let fake = Fake::with(&[("shop", "odd", vec![hostile])]);
    let response = page_of(&fake, "/db/shop/odd/schema");
    assert_eq!(response.status, 200);
    let html = response.body_text();
    assert!(!html.contains("<img src=x") && !html.contains("<script>alert("));
    let paths: Vec<String> = schema_rows(&html).into_iter().map(|row| row.0).collect();
    assert_eq!(
        paths,
        [
            "*(empty name)*".to_string(),
            "$where".to_string(),
            markup.to_string(),
            format!("{markup} > </td><script>alert(2)</script>"),
            format!("{markup} > </td><script>alert(2)</script> > *[ ]*"),
            "_id".to_string(),
            "a".to_string(),
            // The field `b` of `a`, and a field named `a.b`: two rows.
            "a > b".to_string(),
            "a.b".to_string(),
            long,
        ]
    );
    // The name that is too long to list is counted, not shown.
    assert!(!html.contains(&too_long));
    assert_eq!(html.matches("schema-limit").count(), 1);
    assert!(html.contains(
        "1 value at a path whose field names are longer than 512 bytes together was seen and \
         not listed."
    ));
}

#[test]
fn the_schema_page_stops_at_its_bounds_and_says_so() {
    // More distinct paths than are listed.
    let wide: Document = (0..520)
        .map(|i| (format!("f{i:03}"), Bson::Int32(i)))
        .collect();
    let fake = Fake::with(&[("shop", "wide", vec![wide])]);
    let html = page_of(&fake, "/db/shop/wide/schema").body_text();
    assert_eq!(schema_rows(&html).len(), 500);
    assert!(html.contains(
        "The page lists at most 500 distinct paths. 20 values at other paths were seen and are \
         not listed."
    ));

    // More values than are walked: the rest of the sample is not fetched,
    // and its cursor is not left open.
    let heavy = |i: i32| doc! {"_id": i, "row": vec![Bson::Int32(1); 39_998]};
    let fake = Fake::with(&[("shop", "heavy", (1..=30).map(heavy).collect())]);
    let response = page_of(&fake, "/db/shop/heavy/schema");
    assert_eq!(response.status, 200);
    let html = response.body_text();
    // 40,000 values a document: the 250,000th is in the seventh.
    assert!(
        html.contains(
            "The page walks at most 250,000 values of a sample. That many were reached in \
             document 7: the rest of that document and of the sample was not read"
        ),
        "{}",
        between(&html, "id=\"schema-summary\"", "<table")
    );
    assert!(html.contains("<strong>7</strong> sampled, 250,000 values walked."));
    sample_run(&fake);
    // Batches of three: the third batch was the last one fetched.
    assert_eq!(fake.ran("getMore").len(), 2);
    assert_eq!(fake.ran("killCursors").len(), 1);

    // Deeper than is entered.
    let mut nested = Bson::Int32(1);
    for _ in 0..40 {
        nested = Bson::Document(doc! {"d": nested});
    }
    let fake = Fake::with(&[("shop", "deep", vec![doc! {"_id": 1_i32, "top": nested}])]);
    let html = page_of(&fake, "/db/shop/deep/schema").body_text();
    assert_eq!(schema_rows(&html).len(), 17);
    assert!(
        html.contains("1 document or array more than 16 levels down was counted and not entered.")
    );
}

#[test]
fn a_schema_sample_with_nothing_in_it_or_refused_says_so() {
    let fake = Fake::with(&[("shop", "orders", numbered(2)), ("shop", "empty", vec![])]);
    let app = app(&fake);
    for coll in ["empty", "no-such"] {
        let response = app.handle(&authed(&format!("/db/shop/{coll}/schema")));
        assert_eq!(response.status, 200, "{coll}");
        let html = response.body_text();
        assert!(html.contains("No documents were sampled"), "{coll}");
        assert!(!html.contains("id=\"schema-paths\""), "{coll}");
    }
    // Refused by the server: its words, and no table and no "empty".
    fake.fault(
        "aggregate",
        Fault::Refuse("operation exceeded <time> limit"),
    );
    let refused = app.handle(&authed("/db/shop/orders/schema"));
    assert_eq!(refused.status, 502);
    let html = refused.body_text();
    assert_chrome(&html);
    assert_eq!(errors_on(&html), ["operation exceeded <time> limit"]);
    assert!(!html.contains("<time>") && !html.contains("id=\"schema-paths\""));
    assert!(!html.contains("No documents were sampled"));
    // A later batch refused: nothing of the earlier one is shown as if it
    // were the sample.
    let cut = Fake::with(&[("shop", "orders", numbered(9))]);
    cut.fault("getMore", Fault::Refuse("cursor killed"));
    let response = page_of(&cut, "/db/shop/orders/schema");
    assert_eq!(response.status, 502);
    let html = response.body_text();
    assert_eq!(errors_on(&html), ["cursor killed"]);
    assert!(html.contains("<strong>0</strong> sampled") && !html.contains("id=\"schema-paths\""));
    // No reply at all is the error page.
    let down = Fake::with(&[("shop", "orders", numbered(2))]);
    down.fault("aggregate", Fault::Unreachable("the server went away"));
    let response = page_of(&down, "/db/shop/orders/schema");
    assert_eq!(response.status, 500);
    assert!(!response.body_text().contains("id=\"schema-sample\""));
}

/// A fake with `shop.places`: the documents, and geo indexes on `loc`
/// (2dsphere) and `legacy` (2d).
fn places(docs: Vec<Document>) -> Arc<Fake> {
    let fake = Fake::with(&[("shop", "places", docs)]);
    fake.indexes.lock().unwrap().insert(
        ("shop".to_string(), "places".to_string()),
        vec![
            doc! {"v": 2, "key": {"kind": 1, "loc": "2dsphere"}, "name": "kind_1_loc_2dsphere"},
            doc! {"v": 2, "key": {"legacy": "2d"}, "name": "legacy_2d"},
        ],
    );
    fake
}

/// Every attribute `name` of the plot.
fn attributes<'a>(html: &'a str, name: &str) -> Vec<&'a str> {
    let svg = between(html, "<svg", "</svg>");
    svg.split(&format!(" {name}=\""))
        .skip(1)
        .map(|rest| rest.split('"').next().unwrap())
        .collect()
}

/// The `_id` each shape of the plot says it is of, in the order drawn.
fn titles(html: &str) -> Vec<String> {
    between(html, "<svg", "</svg>")
        .split("<title>")
        .skip(1)
        .map(|rest| unescape(rest.split("</title>").next().unwrap()))
        .collect()
}

#[test]
fn the_geo_page_draws_the_sampled_geometries_of_an_indexed_field() {
    let fake = places(vec![
        doc! {"_id": 1_i32, "loc": {"type": "Point", "coordinates": [-73.97, 40.77]}},
        doc! {"_id": 2_i32, "loc": {"type": "LineString",
        "coordinates": [[-74.0, 40.7], [-73.9, 40.8]]}},
        doc! {"_id": 3_i32, "loc": {"type": "Polygon", "coordinates":
        [[[-74.0, 40.7], [-74.0, 40.8], [-73.9, 40.8], [-74.0, 40.7]]]}},
        doc! {"_id": 4_i32, "loc": {"type": "MultiPoint",
        "coordinates": [[-73.95, 40.75], [-73.96, 40.76]]}},
        doc! {"_id": 5_i32, "legacy": [1_i32, 2_i32]},
        doc! {"_id": 6_i32, "loc": "not a geometry"},
    ]);
    let app = app(&fake);
    let response = app.handle(&authed("/db/shop/places/geo"));
    assert_eq!(response.status, 200);
    let html = response.body_text();
    assert_chrome(&html);
    // The indexes, then a sample of the first geo field and nothing else
    // of the documents.
    assert_eq!(
        sample_run(&fake),
        doc! {"aggregate": "places",
        "pipeline": [{"$sample": {"size": 200_i64}}, {"$project": {"loc": 1}}],
        "cursor": {"batchSize": 50}, "maxTimeMS": 30_000_i64}
    );
    assert_eq!(fake.seen.lock().unwrap()[0].0, "listIndexes");
    assert!(html.contains("<option value=\"loc\" selected>loc (2dsphere)</option>"));
    assert!(html.contains("<option value=\"legacy\" >legacy (2d)</option>"));
    assert!(html.contains("<option value=\"200\" selected>"));
    assert!(html.contains("<strong>This is a plot, not a map.</strong>"));
    assert!(
        html.contains("<strong>6</strong> sampled, 4 documents drawn,\n    9 vertices."),
        "{html}"
    );
    assert!(html.contains("1 sampled document has nothing at the field."));
    assert!(html.contains("1 sampled document has a value there that is not a geometry"));
    assert_eq!(html.matches("<circle class=\"geo-point\"").count(), 3);
    assert_eq!(html.matches("<polyline class=\"geo-line\"").count(), 1);
    assert_eq!(html.matches("<path class=\"geo-polygon\"").count(), 1);
    // Each shape says whose it is: areas first, points on top.
    assert_eq!(titles(&html), ["3", "2", "1", "4", "4"]);
    // The table lists each document once, linked to its page.
    let listed = between(&html, "id=\"geo-features\"", "</table>");
    assert_eq!(listed.matches("<td class=\"doc-id\">").count(), 4);
    assert!(
        listed.contains(&format!(
            "<a href=\"/db/shop/places/docs/{}\">3</a></td>",
            token_of(3)
        )),
        "{listed}"
    );
    assert!(listed.contains("<td>Polygon</td>") && listed.contains("<td>MultiPoint</td>"));
    // No script, no handler and nothing fetched from anywhere else.
    let svg = between(&html, "<svg", "</svg>");
    assert!(!svg.contains("<script") && !svg.contains(" on") && !svg.contains("href"));
    let page = between(&html, "<main", "</main>");
    assert!(!page.contains("<script") && !page.contains("http://") && !page.contains("https://"));

    // The other field, and a size of the list.
    fake.seen.lock().unwrap().clear();
    let html = app
        .handle(&authed("/db/shop/places/geo?field=legacy&size=500"))
        .body_text();
    let sample = sample_run(&fake);
    assert_eq!(
        sample.get_array("pipeline").unwrap(),
        &vec![
            Bson::Document(doc! {"$sample": {"size": 500_i64}}),
            Bson::Document(doc! {"$project": {"legacy": 1}})
        ]
    );
    assert!(html.contains("<option value=\"legacy\" selected>legacy (2d)</option>"));
    assert!(html.contains("<td>legacy point</td>"));
    assert_eq!(html.matches("<circle class=\"geo-point\"").count(), 1);
    // A field the address names that has no geo index is never asked for.
    for asked in ["kind", "_id", "$where", "<b>loc</b>", "loc.coordinates"] {
        fake.seen.lock().unwrap().clear();
        let html = app
            .handle(&authed(&format!(
                "/db/shop/places/geo?field={}&size=99",
                encoded(asked)
            )))
            .body_text();
        let sample = sample_run(&fake);
        assert_eq!(
            sample.get_array("pipeline").unwrap()[1],
            Bson::Document(doc! {"$project": {"loc": 1}}),
            "{asked}"
        );
        assert!(html.contains("<option value=\"200\" selected>") && !html.contains("<b>loc</b>"));
    }
}

#[test]
fn a_collection_without_a_geo_index_has_no_plot_and_is_not_sampled() {
    let fake = indexed(3);
    fake.indexes.lock().unwrap().clear();
    let app = app(&fake);
    for coll in ["orders", "no-such"] {
        let response = app.handle(&authed(&format!("/db/shop/{coll}/geo")));
        assert_eq!(response.status, 200, "{coll}");
        let html = response.body_text();
        assert!(html.contains("id=\"geo-no-index\""), "{coll}");
        assert!(html.contains(&format!("href=\"/db/shop/{coll}/indexes\"")));
        assert!(!html.contains("<svg") && !html.contains("id=\"geo-sample\""));
    }
    assert!(fake.ran("aggregate").is_empty());

    // An index, and nothing drawable in the sample.
    let fake = places(vec![
        doc! {"_id": 1_i32},
        doc! {"_id": 2_i32, "loc": Bson::Null},
    ]);
    let html = page_of(&fake, "/db/shop/places/geo").body_text();
    assert!(html.contains("id=\"geo-nothing\"") && !html.contains("<svg"));
    assert!(html.contains("<strong>2</strong> sampled, 0 documents drawn"));
}

#[test]
fn a_stored_geometry_reaches_the_geo_page_as_numbers_and_its_id_as_text() {
    let breakout = "\"></title></svg><script>alert(1)</script><img src=x onerror=alert(2)>";
    let fake = Fake::with(&[(
        "shop",
        "places",
        vec![
            // An id that tries to leave its element.
            doc! {"_id": breakout, "loc": {"type": "Point", "coordinates": [1, 2],
            "name": "</script><script>alert(3)</script>", "onload": "alert(4)"}},
            // A type and coordinates that are text: not a geometry.
            doc! {"_id": 2_i32,
            "loc": {"type": "<script>alert(5)</script>", "coordinates": [1, 2]}},
            doc! {"_id": 3_i32, "loc": {"type": "Point",
            "coordinates": ["1\" onmouseover=\"alert(6)", "2"]}},
            // A third member of a position is allowed, and is never drawn.
            doc! {"_id": 4_i32, "loc": {"type": "LineString", "coordinates":
            [[0, 0], [1, 1, "</polyline><script>alert(7)</script>"]]}},
            doc! {"_id": 5_i32,
            "loc": {"type": "Point", "coordinates": [f64::NAN, f64::INFINITY]}},
            doc! {"_id": {"k": "<b>id</b>"}, "loc": [3, 4]},
        ],
    )]);
    // The index's own field name is the user's text too.
    let hostile_field = "loc\"><script>alert(8)</script>";
    let mut odd_key = Document::new();
    odd_key.insert(hostile_field, "2d");
    fake.indexes.lock().unwrap().insert(
        ("shop".to_string(), "places".to_string()),
        vec![
            doc! {"v": 2, "key": {"loc": "2dsphere"}, "name": "loc_2dsphere"},
            doc! {"v": 2, "key": odd_key, "name": "odd"},
        ],
    );
    let app = app(&fake);
    let response = app.handle(&authed("/db/shop/places/geo"));
    assert_eq!(response.status, 200);
    let html = response.body_text();
    for raw in [
        "<script>alert(",
        "<img src=x",
        "onmouseover=\"alert",
        "</title></svg>",
        "<b>id</b>",
    ] {
        assert!(!html.contains(raw), "{raw:?} reached the page unescaped");
    }
    // What a geometry holds besides its coordinates is not on the page at all.
    for never in ["alert(3)", "alert(4)", "alert(5)", "alert(6)", "alert(7)"] {
        assert!(!html.contains(never), "{never}");
    }
    assert!(html.contains("3 sampled documents have a value there that is not a geometry"));
    assert!(html.contains("<strong>6</strong> sampled, 3 documents drawn"));
    // What the SVG holds of the documents: numbers its attributes are made
    // of, and each `_id` as the text of a title.
    assert_eq!(titles(&html), ["4", breakout, "{\"k\":\"<b>id</b>\"}"]);
    let made_of = |text: &str, allowed: &str| {
        text.chars()
            .all(|c| c.is_ascii_digit() || allowed.contains(c))
    };
    for name in ["cx", "cy", "x1", "y1", "x2", "y2", "x", "y"] {
        let values = attributes(&html, name);
        assert!(!values.is_empty(), "{name}");
        assert!(
            values.iter().all(|v| made_of(v, ".-")),
            "{name}: {values:?}"
        );
    }
    assert!(attributes(&html, "points")
        .iter()
        .all(|v| made_of(v, ".-, ")));
    assert!(attributes(&html, "viewBox")
        .iter()
        .all(|v| made_of(v, ". ")));
    // Nothing in the plot but the elements the template writes.
    let svg = between(&html, "<svg", "</svg>");
    let mut tags: Vec<&str> = svg
        .split('<')
        .skip(1)
        .map(|rest| rest.split([' ', '>', '\n']).next().unwrap())
        .filter(|tag| !tag.starts_with('/'))
        .collect();
    tags.sort_unstable();
    tags.dedup();
    assert_eq!(tags, ["circle", "line", "polyline", "text", "title"]);
    // The hostile field is offered as text, and asked for as it is stored.
    assert!(unescape(&html).contains(&format!("<option value=\"{hostile_field}\" >")));
    fake.seen.lock().unwrap().clear();
    let html = app
        .handle(&authed(&format!(
            "/db/shop/places/geo?field={}",
            encoded(hostile_field)
        )))
        .body_text();
    assert!(!html.contains("<script>alert("));
    let mut wanted = Document::new();
    wanted.insert(hostile_field, 1_i32);
    assert_eq!(
        sample_run(&fake).get_array("pipeline").unwrap()[1],
        Bson::Document(doc! {"$project": wanted})
    );
}

#[test]
fn the_geo_plot_stops_at_its_number_of_vertices_and_says_so() {
    let line = |id: i32, vertices: usize| {
        let coordinates: Vec<Bson> = (0..vertices)
            .map(|i| Bson::Array(vec![Bson::Double(i as f64 / 1000.0), Bson::Int32(id)]))
            .collect();
        doc! {"_id": id, "loc": {"type": "LineString", "coordinates": coordinates}}
    };
    // One geometry too large for the plot, between two that fit.
    let fake = places(vec![line(1, 10), line(2, 20_001), line(3, 10)]);
    let html = page_of(&fake, "/db/shop/places/geo").body_text();
    assert!(html.contains(
        "The plot holds at most 20,000 vertices. 1 document was not drawn because it would have \
         held more."
    ));
    assert!(!html.contains("The plot is full"));
    assert!(html.contains("<strong>3</strong> sampled, 2 documents drawn,\n    20 vertices."));
    assert_eq!(html.matches("<polyline class=\"geo-line\"").count(), 2);

    // A sample that fills the plot: the rest is not fetched.
    let fake = places((1..=30).map(|id| line(id, 4000)).collect());
    let html = page_of(&fake, "/db/shop/places/geo").body_text();
    assert!(html.contains("<strong>5</strong> sampled, 5 documents drawn,\n    20,000 vertices."));
    assert!(
        html.contains("The plot is full (20,000 vertices): the rest of the sample was not read.")
    );
    sample_run(&fake);
    assert_eq!(fake.ran("getMore").len(), 1);
    assert_eq!(fake.ran("killCursors").len(), 1);

    // More documents than the table lists: all drawn, a hundred listed.
    let dots = (1..=130)
        .map(|id| doc! {"_id": id, "loc": [id, id]})
        .collect();
    let fake = places(dots);
    let html = page_of(&fake, "/db/shop/places/geo").body_text();
    assert_eq!(html.matches("<circle class=\"geo-point\"").count(), 130);
    let listed = between(&html, "id=\"geo-features\"", "</table>");
    assert_eq!(listed.matches("<td class=\"doc-id\">").count(), 100);
    assert!(html.contains("And 30 more that are drawn and not listed."));
}

#[test]
fn a_geo_page_the_server_refuses_says_so_in_its_words() {
    let fake = places(vec![doc! {"_id": 1_i32, "loc": [1, 2]}]);
    let app = app(&fake);
    fake.fault("listIndexes", Fault::Refuse("no <indexes> for you"));
    let refused = app.handle(&authed("/db/shop/places/geo"));
    assert_eq!(refused.status, 502);
    let html = refused.body_text();
    assert_chrome(&html);
    assert_eq!(errors_on(&html), ["no <indexes> for you"]);
    // Not "there is no geo index": the page does not know.
    assert!(!html.contains("id=\"geo-no-index\"") && !html.contains("<svg"));
    assert!(fake.ran("aggregate").is_empty());

    fake.faults.lock().unwrap().clear();
    fake.fault("aggregate", Fault::Refuse("operation exceeded time limit"));
    let refused = app.handle(&authed("/db/shop/places/geo"));
    assert_eq!(refused.status, 502);
    let html = refused.body_text();
    assert_eq!(errors_on(&html), ["operation exceeded time limit"]);
    assert!(!html.contains("<svg") && !html.contains("id=\"geo-nothing\""));
    assert!(html.contains("id=\"geo-sample\""));
}

#[test]
fn with_access_control_the_schema_and_geo_pages_are_reads_of_the_user() {
    let fake = shop_and_hr();
    for key in [("shop", "orders"), ("hr", "people")] {
        fake.indexes.lock().unwrap().insert(
            (key.0.to_string(), key.1.to_string()),
            vec![doc! {"v": 2, "key": {"loc": "2dsphere"}, "name": "loc_2dsphere"}],
        );
    }
    let app = app(&fake);
    let pages = [
        "/db/shop/orders/schema",
        "/db/shop/orders/geo",
        "/db/hr/people/schema",
        "/db/hr/people/geo",
    ];
    // No session: the login, and the server is asked nothing.
    for url in pages {
        let response = app.handle(&authed(url).with_header("Cookie", TOKEN_COOKIE));
        assert_eq!(response.status, 303, "{url}");
        assert_eq!(response.header("Location"), Some("/login"), "{url}");
    }
    assert!(fake.ran("aggregate").is_empty() && fake.ran("listIndexes").is_empty());

    // `reader` reads `shop`, and not `hr`: the server's refusal, a 403.
    let reader = log_in(&app, "reader", "reader-pw");
    for url in &pages[..2] {
        let response = app.handle(&visit(url, &reader));
        assert_eq!(response.status, 200, "{url}");
        assert!(
            response.body_text().contains("<strong>3</strong> sampled"),
            "{url}"
        );
    }
    for (url, command) in [(pages[2], "aggregate"), (pages[3], "listIndexes")] {
        let response = app.handle(&visit(url, &reader));
        assert_eq!(response.status, 403, "{url}");
        let html = response.body_text();
        assert_chrome(&html);
        assert!(html.contains("reader@admin"));
        assert_eq!(
            errors_on(&html),
            [format!(
                "not authorized on hr to execute command {{ {command}: 1 }}"
            )]
        );
        assert!(!html.contains("row-1") && !html.contains("<svg"));
        assert!(!html.contains("id=\"schema-paths\""));
    }
    // `root` reads both.
    let root = log_in(&app, "root", "root-pw");
    for url in pages {
        assert_eq!(app.handle(&visit(url, &root)).status, 200, "{url}");
    }
}

#[test]
fn a_sample_that_takes_long_holds_up_none_of_the_other_pages() {
    for url in ["/db/shop/orders/schema", "/db/shop/orders/geo"] {
        // Without access control every page shares one connection: the
        // sample must not be on it.
        let fake = indexed(5);
        let app = Arc::new(app(&fake));
        *fake.slow.lock().unwrap() = Some("aggregate".to_string());
        let slow = {
            let app = app.clone();
            std::thread::spawn(move || app.handle(&authed(url)))
        };
        wait_until_held(&fake);
        let (tell, told) = std::sync::mpsc::channel();
        let others = {
            let app = app.clone();
            std::thread::spawn(move || {
                for page in [
                    "/db",
                    "/db/shop/orders",
                    "/db/shop/orders/indexes",
                    "/server",
                ] {
                    tell.send((page, app.handle(&authed(page)).status)).unwrap();
                }
            })
        };
        for _ in 0..4 {
            let (page, status) = told
                .recv_timeout(Duration::from_secs(20))
                .unwrap_or_else(|_| panic!("{url}: the other pages waited for the sample"));
            assert_eq!(status, 200, "{url}: {page}");
        }
        others.join().unwrap();
        assert!(!slow.is_finished(), "{url}");
        let_go(&fake);
        assert_eq!(slow.join().unwrap().status, 200, "{url}");
    }
}
