//! xact.c's transaction state: the `TransactionState` stack, its block
//! states, and the DEBUG5 trace of it (`ShowTransactionState`).
//!
//! The server's own transaction machinery (the storage transaction, the
//! savepoints' undo journal, `in_transaction` and its kin) does the work.
//! This is PostgreSQL's account of it, moved where PostgreSQL moves it: by
//! `postgres.c`'s `start_xact_command` / `finish_xact_command` around each
//! command, by the transaction statements, which only set a block state
//! that the finish then acts on, and by `AbortCurrentTransaction` at an
//! error. What it decides here is when a subtransaction starts, commits
//! and aborts, which is what gives each its own xid ([`crate::xids`]).
//!
//! [`Xact`] is the state machine, pure; `PgHandler`'s `xact_*` methods move
//! it and send the trace.

use super::*;
use crate::client_messages::DEBUG5;
use crate::xids::LevelXids;

/// xact.c's `TransState`: a level's state from the system's side.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Trans {
    Default,
    InProgress,
    Abort,
}

impl Trans {
    /// `TransStateAsString`.
    fn name(self) -> &'static str {
        match self {
            Trans::Default => "DEFAULT",
            Trans::InProgress => "INPROGRESS",
            Trans::Abort => "ABORT",
        }
    }
}

/// xact.c's `TBlockState`: a level's state from the client's side.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Block {
    Default,
    Started,
    Begin,
    InProgress,
    ImplicitInProgress,
    End,
    Abort,
    AbortEnd,
    AbortPending,
    Prepare,
    SubBegin,
    SubInProgress,
    SubRelease,
    SubCommit,
    SubAbort,
    SubAbortEnd,
    SubAbortPending,
    SubRestart,
    SubAbortRestart,
}

impl Block {
    /// `BlockStateAsString`.
    fn name(self) -> &'static str {
        match self {
            Block::Default => "DEFAULT",
            Block::Started => "STARTED",
            Block::Begin => "BEGIN",
            Block::InProgress => "INPROGRESS",
            Block::ImplicitInProgress => "IMPLICIT_INPROGRESS",
            Block::End => "END",
            Block::Abort => "ABORT",
            Block::AbortEnd => "ABORT_END",
            Block::AbortPending => "ABORT_PENDING",
            Block::Prepare => "PREPARE",
            Block::SubBegin => "SUBBEGIN",
            Block::SubInProgress => "SUBINPROGRESS",
            Block::SubRelease => "SUBRELEASE",
            Block::SubCommit => "SUBCOMMIT",
            Block::SubAbort => "SUBABORT",
            Block::SubAbortEnd => "SUBABORT_END",
            Block::SubAbortPending => "SUBABORT_PENDING",
            Block::SubRestart => "SUBRESTART",
            Block::SubAbortRestart => "SUBABORT_RESTART",
        }
    }
}

/// xact.c's `TransactionStateData`, less the xids, which `xids.rs` keeps.
#[derive(Clone, Debug)]
struct Level {
    /// A savepoint's name.
    name: Option<String>,
    trans: Trans,
    block: Block,
    subid: u32,
    /// `client_min_messages` as the level started: what its abort puts
    /// back (`AtEOSubXact_GUC`). The top level has none.
    messages: Option<String>,
}

/// `TopSubTransactionId`.
const TOP_SUBID: u32 = 1;

/// What the state machine asks of the server.
pub(crate) trait Env {
    /// `ShowTransactionState`, when the client would be sent it. `line`
    /// gives a level's text from its xids and the command counter.
    fn show(&mut self, depth: usize, line: &dyn Fn(usize, &LevelXids, &str) -> String);
    /// A top-level transaction starts: it has no xid and is at command 0.
    fn show_fresh(&mut self, line: &dyn Fn(usize, &LevelXids, &str) -> String);
    /// `StartSubTransaction` has pushed a level.
    fn start_sub(&mut self);
    /// `CommitSubTransaction` (`AtSubCommit_childXids`).
    fn commit_sub(&mut self);
    /// `AbortSubTransaction` (`RecordTransactionAbort(true)`, and
    /// `AtEOSubXact_GUC`: `messages` is `client_min_messages` as the level
    /// started, which decides what is sent from here on).
    fn abort_sub(&mut self, messages: Option<&str>);
    /// `client_min_messages` now.
    fn messages(&self) -> String;
    /// `CleanupSubTransaction` popped the level.
    fn cleanup_sub(&mut self);
}

/// A backend's transaction state: the stack, its outermost level first
/// (never empty), and the last subtransaction id given out.
#[derive(Debug)]
pub(crate) struct Xact {
    levels: Vec<Level>,
    last_subid: u32,
    /// `xact_started` (postgres.c): a command is open, for the next
    /// `finish` to end.
    started: bool,
}

impl Default for Xact {
    fn default() -> Self {
        Self {
            levels: vec![Level {
                name: None,
                trans: Trans::Default,
                block: Block::Default,
                subid: TOP_SUBID,
                messages: None,
            }],
            last_subid: TOP_SUBID,
            started: false,
        }
    }
}

impl Xact {
    fn cur(&mut self) -> &mut Level {
        self.levels.last_mut().expect("the top level always is")
    }

    fn block(&self) -> Block {
        self.levels
            .last()
            .map_or(Block::Default, |level| level.block)
    }

    /// `ShowTransactionStateRec`: a line for each level, outermost first.
    fn show(&self, func: &str, env: &mut dyn Env) {
        env.show(self.levels.len(), &|i, xids, cid| {
            self.line(func, i, xids, cid)
        });
    }

    fn line(&self, func: &str, i: usize, xids: &LevelXids, cid: &str) -> String {
        let level = &self.levels[i];
        let mut out = format!(
            "{func}({}) name: {}; blockState: {}; state: {}, xid/subid/cid: {}/{}/{cid}",
            i + 1,
            level.name.as_deref().unwrap_or("unnamed"),
            level.block.name(),
            level.trans.name(),
            xids.xid.unwrap_or(0) & 0xFFFF_FFFF,
            level.subid,
        );
        for (n, child) in xids.children.iter().enumerate() {
            out.push_str(if n == 0 { ", children: " } else { " " });
            out.push_str(&(child & 0xFFFF_FFFF).to_string());
        }
        out
    }

    // ------------------------------------------- the transaction's levels

    /// `StartTransaction`.
    fn start_transaction(&mut self, env: &mut dyn Env) {
        *self = Self {
            started: self.started,
            ..Self::default()
        };
        self.cur().trans = Trans::InProgress;
        env.show_fresh(&|i, xids, cid| self.line("StartTransaction", i, xids, cid));
    }

    /// `CommitTransaction` / `PrepareTransaction`, as far as the state goes:
    /// the caller does the rest, and its failure aborts a transaction this
    /// has already closed.
    fn end_transaction(&mut self, func: &str, env: &mut dyn Env) {
        self.show(func, env);
        self.reset();
    }

    /// The transaction is over (`CleanupTransaction`, or a commit).
    fn reset(&mut self) {
        let top = &mut self.levels[0];
        top.trans = Trans::Default;
        top.block = Block::Default;
        self.levels.truncate(1);
    }

    /// `PushTransaction`.
    fn push(&mut self, name: Option<String>) {
        self.last_subid += 1;
        self.levels.push(Level {
            name,
            trans: Trans::Default,
            block: Block::SubBegin,
            subid: self.last_subid,
            messages: None,
        });
    }

    /// `StartSubTransaction`.
    fn start_sub(&mut self, env: &mut dyn Env) {
        let messages = env.messages();
        let level = self.cur();
        level.trans = Trans::InProgress;
        level.messages = Some(messages);
        env.start_sub();
        self.show("StartSubTransaction", env);
        self.cur().block = Block::SubInProgress;
    }

    /// `CommitSubTransaction`.
    fn commit_sub(&mut self, env: &mut dyn Env) {
        self.show("CommitSubTransaction", env);
        env.commit_sub();
        self.pop();
    }

    /// `AbortSubTransaction`.
    fn abort_sub(&mut self, env: &mut dyn Env) {
        self.show("AbortSubTransaction", env);
        let level = self.cur();
        level.trans = Trans::Abort;
        env.abort_sub(level.messages.as_deref());
    }

    /// `CleanupSubTransaction`.
    fn cleanup_sub(&mut self, env: &mut dyn Env) {
        self.show("CleanupSubTransaction", env);
        env.cleanup_sub();
        self.pop();
    }

    /// `PopTransaction`: never the top level.
    fn pop(&mut self) {
        if self.levels.len() > 1 {
            self.levels.pop();
        }
    }

    // ------------------------------------------------ postgres.c's commands

    /// `start_xact_command` (`StartTransactionCommand`).
    pub(crate) fn start(&mut self, env: &mut dyn Env) {
        if self.started {
            return;
        }
        self.started = true;
        if self.block() == Block::Default {
            self.start_transaction(env);
            self.cur().block = Block::Started;
        }
    }

    /// No command is open and no transaction is.
    pub(crate) fn idle(&self) -> bool {
        !self.started && self.block() == Block::Default
    }

    /// `finish_xact_command` (`CommitTransactionCommand`). Does nothing
    /// when no command is open.
    pub(crate) fn finish(&mut self, env: &mut dyn Env) {
        if std::mem::take(&mut self.started) {
            self.commit_command(env);
        }
    }

    /// `CommitTransactionCommand`: act on the block state. (The command
    /// counter its INPROGRESS cases advance is `xids.rs`'s.)
    fn commit_command(&mut self, env: &mut dyn Env) {
        match self.block() {
            Block::Default
            | Block::InProgress
            | Block::ImplicitInProgress
            | Block::SubInProgress
            | Block::Abort
            | Block::SubAbort => {}
            Block::Started | Block::End => self.end_transaction("CommitTransaction", env),
            Block::Prepare => self.end_transaction("PrepareTransaction", env),
            Block::Begin => self.cur().block = Block::InProgress,
            Block::AbortEnd | Block::AbortPending => self.reset(),
            Block::SubBegin => self.start_sub(env),
            Block::SubRelease => {
                while self.block() == Block::SubRelease {
                    self.commit_sub(env);
                }
            }
            Block::SubCommit => {
                while self.block() == Block::SubCommit {
                    self.commit_sub(env);
                }
                self.commit_command(env);
            }
            Block::SubAbortEnd => {
                self.cleanup_sub(env);
                self.commit_command(env);
            }
            Block::SubAbortPending => {
                self.abort_sub(env);
                self.cleanup_sub(env);
                self.commit_command(env);
            }
            // The savepoint is defined again, its name kept, as a new
            // subtransaction.
            Block::SubRestart => {
                let name = self.cur().name.take();
                self.abort_sub(env);
                self.cleanup_sub(env);
                self.push(name);
                self.start_sub(env);
            }
            Block::SubAbortRestart => {
                let name = self.cur().name.take();
                self.cleanup_sub(env);
                self.push(name);
                self.start_sub(env);
            }
        }
    }

    /// `AbortCurrentTransaction`: an error ended the command.
    pub(crate) fn abort(&mut self, env: &mut dyn Env) {
        self.started = false;
        loop {
            match self.block() {
                Block::Default | Block::Abort | Block::SubAbort => return,
                Block::InProgress => {
                    let top = self.cur();
                    top.trans = Trans::Abort;
                    top.block = Block::Abort;
                    return;
                }
                Block::Started
                | Block::ImplicitInProgress
                | Block::Begin
                | Block::End
                | Block::AbortEnd
                | Block::AbortPending
                | Block::Prepare => return self.reset(),
                Block::SubInProgress => {
                    self.abort_sub(env);
                    self.cur().block = Block::SubAbort;
                    return;
                }
                Block::SubBegin
                | Block::SubRelease
                | Block::SubCommit
                | Block::SubAbortPending
                | Block::SubRestart => {
                    self.abort_sub(env);
                    self.cleanup_sub(env);
                }
                Block::SubAbortEnd | Block::SubAbortRestart => self.cleanup_sub(env),
            }
        }
    }

    // --------------------------------------------- transaction statements

    /// `BeginTransactionBlock`. Its WARNING in an open block is the
    /// caller's, here and below.
    pub(crate) fn begin_block(&mut self) {
        if matches!(self.block(), Block::Started | Block::ImplicitInProgress) {
            self.cur().block = Block::Begin;
        }
    }

    /// `BeginImplicitTransactionBlock`.
    pub(crate) fn begin_implicit(&mut self) {
        if self.block() == Block::Started {
            self.cur().block = Block::ImplicitInProgress;
        }
    }

    /// `EndImplicitTransactionBlock`.
    pub(crate) fn end_implicit(&mut self) {
        if self.block() == Block::ImplicitInProgress {
            self.cur().block = Block::Started;
        }
    }

    /// `EndTransactionBlock`: COMMIT.
    pub(crate) fn end_block(&mut self) {
        match self.block() {
            Block::InProgress | Block::ImplicitInProgress => self.cur().block = Block::End,
            Block::Abort => self.cur().block = Block::AbortEnd,
            Block::SubInProgress => {
                for level in &mut self.levels[1..] {
                    level.block = Block::SubCommit;
                }
                self.levels[0].block = Block::End;
            }
            Block::SubAbort => self.abort_levels(),
            _ => {}
        }
    }

    /// `PrepareTransactionBlock`.
    pub(crate) fn prepare_block(&mut self) {
        self.end_block();
        if self.levels[0].block == Block::End {
            self.levels[0].block = Block::Prepare;
        }
    }

    /// `UserAbortTransactionBlock`: ROLLBACK.
    pub(crate) fn abort_block(&mut self) {
        match self.block() {
            Block::InProgress | Block::Started | Block::ImplicitInProgress => {
                self.cur().block = Block::AbortPending
            }
            Block::Abort => self.cur().block = Block::AbortEnd,
            Block::SubInProgress | Block::SubAbort => self.abort_levels(),
            _ => {}
        }
    }

    /// Every level is to be rolled back, from inside a subtransaction.
    fn abort_levels(&mut self) {
        Self::abort_subs(&mut self.levels[1..]);
        let top = &mut self.levels[0];
        top.block = match top.block {
            Block::Abort => Block::AbortEnd,
            _ => Block::AbortPending,
        };
    }

    fn abort_subs(subs: &mut [Level]) {
        for level in subs {
            level.block = match level.block {
                Block::SubAbort => Block::SubAbortEnd,
                _ => Block::SubAbortPending,
            };
        }
    }

    /// `AND CHAIN`, once the block has ended: the next one starts at once
    /// (`CommitTransactionCommand`'s `s->chain`).
    pub(crate) fn chain(&mut self, env: &mut dyn Env) {
        if self.block() == Block::Default {
            self.start_transaction(env);
            self.cur().block = Block::InProgress;
        }
    }

    /// `DefineSavepoint`.
    pub(crate) fn define_savepoint(&mut self, name: &str) {
        if matches!(self.block(), Block::InProgress | Block::SubInProgress) {
            self.push(Some(name.to_string()));
        }
    }

    /// The innermost level of that name.
    fn savepoint(&self, name: &str) -> Option<usize> {
        self.levels
            .iter()
            .rposition(|l| l.name.as_deref() == Some(name))
    }

    /// `ReleaseSavepoint`.
    pub(crate) fn release_savepoint(&mut self, name: &str) {
        if self.block() != Block::SubInProgress {
            return;
        }
        if let Some(target) = self.savepoint(name) {
            for level in &mut self.levels[target..] {
                level.block = Block::SubRelease;
            }
        }
    }

    /// `RollbackToSavepoint`.
    pub(crate) fn rollback_to_savepoint(&mut self, name: &str) {
        if !matches!(self.block(), Block::SubInProgress | Block::SubAbort) {
            return;
        }
        if let Some(target) = self.savepoint(name) {
            Self::abort_subs(&mut self.levels[target + 1..]);
            let level = &mut self.levels[target];
            level.block = match level.block {
                Block::SubAbort => Block::SubAbortRestart,
                _ => Block::SubRestart,
            };
        }
    }

    // --------------------------------- PL/pgSQL's internal subtransactions

    /// `BeginInternalSubTransaction`, as PL/pgSQL calls it, unnamed. (It
    /// commits and starts a command, which leaves `started` as it was.)
    pub(crate) fn begin_internal_sub(&mut self, env: &mut dyn Env) {
        self.push(None);
        self.start_sub(env);
    }

    /// `ReleaseCurrentSubTransaction`.
    pub(crate) fn release_current_sub(&mut self, env: &mut dyn Env) {
        if self.block() == Block::SubInProgress {
            self.commit_sub(env);
        }
    }

    /// `RollbackAndReleaseCurrentSubTransaction`.
    pub(crate) fn rollback_current_sub(&mut self, env: &mut dyn Env) {
        match self.block() {
            Block::SubInProgress => {
                self.abort_sub(env);
                self.cleanup_sub(env);
            }
            Block::SubAbort => self.cleanup_sub(env),
            _ => {}
        }
    }
}

/// [`Env`] over a session: its xids, and its client's messages.
struct Session<'a> {
    h: &'a PgHandler,
    /// `client_min_messages` where it is not the session's own just now:
    /// the server puts a savepoint's settings back before (ROLLBACK TO) or
    /// after (ROLLBACK) the state moves, PostgreSQL as each level aborts.
    messages: Option<String>,
    /// A level aborted.
    aborted: bool,
}

impl Session<'_> {
    fn pid(&self) -> i32 {
        self.h
            .backend_pid
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    fn traced(&self) -> bool {
        match &self.messages {
            Some(min) => crate::client_messages::level_reaches_client(DEBUG5, min),
            None => self.h.debug_reaches_client(DEBUG5),
        }
    }
}

impl Env for Session<'_> {
    fn show(&mut self, depth: usize, line: &dyn Fn(usize, &LevelXids, &str) -> String) {
        if !self.traced() {
            return;
        }
        let levels = xids::levels(&self.h.storage, self.pid());
        let (cid, used) = self.h.trace_command();
        let cid = format!("{cid}{}", if used { " (used)" } else { "" });
        let none = LevelXids::default();
        for i in 0..depth {
            let xids = levels.get(i).unwrap_or(&none);
            self.h.debug_sent(line(i, xids, &cid));
        }
    }

    fn show_fresh(&mut self, line: &dyn Fn(usize, &LevelXids, &str) -> String) {
        if self.traced() {
            self.h.debug_sent(line(0, &LevelXids::default(), "0"));
        }
    }

    fn start_sub(&mut self) {
        xids::start_sub(&self.h.storage, self.pid());
    }

    fn commit_sub(&mut self) {
        xids::commit_sub(&self.h.storage, self.pid());
    }

    fn abort_sub(&mut self, messages: Option<&str>) {
        xids::abort_sub(&self.h.storage, self.pid());
        self.aborted = true;
        if let Some(min) = messages {
            self.messages = Some(min.to_string());
        }
    }

    fn messages(&self) -> String {
        match &self.messages {
            Some(min) => min.clone(),
            None => self.h.client_min_messages(),
        }
    }

    fn cleanup_sub(&mut self) {
        xids::cleanup_sub(&self.h.storage, self.pid());
    }
}

impl PgHandler {
    /// Move the session's transaction state.
    pub(crate) fn xact(&self, f: impl FnOnce(&mut Xact, &mut dyn Env)) {
        self.xact_from(None, f);
    }

    /// [`Self::xact`] where the session's settings have moved already and
    /// `client_min_messages` was `messages` before they did. Whether a
    /// subtransaction aborted.
    pub(crate) fn xact_from(
        &self,
        messages: Option<String>,
        f: impl FnOnce(&mut Xact, &mut dyn Env),
    ) -> bool {
        let mut xact = self.xact.lock().unwrap_or_else(|e| e.into_inner());
        let mut session = Session {
            h: self,
            messages,
            aborted: false,
        };
        f(&mut xact, &mut session);
        session.aborted
    }

    /// `start_xact_command`.
    pub(crate) fn xact_start(&self) {
        self.enable_statement_timeout();
        self.stat_xact_start();
        self.xact(|x, env| x.start(env));
    }

    /// `finish_xact_command`: before the commit itself, whose trace comes
    /// first, and before the xid it prints is let go.
    pub(crate) fn xact_finish(&self) {
        self.xact(|x, env| x.finish(env));
    }

    /// `AbortCurrentTransaction`.
    pub(crate) fn xact_abort(&self) {
        self.stat_xact_failed();
        if self.xact_from(None, |x, env| x.abort(env)) {
            self.restore_aborted_savepoint_settings();
        }
    }

    /// `currentCommandId`, and whether a write used it. The last statement
    /// of a simple query commits where any other command is closed by a
    /// `CommandCounterIncrement`; `execute` makes one after every row
    /// write, so the one after the last is taken back here.
    fn trace_command(&self) -> (u32, bool) {
        let pid = self.backend_pid.load(std::sync::atomic::Ordering::Relaxed);
        let (id, used) = xids::command(&self.storage, pid);
        let closing = self
            .closing_command
            .load(std::sync::atomic::Ordering::Relaxed);
        match id.checked_sub(1) {
            Some(closed) if closing && !used => (closed, true),
            _ => (id, used),
        }
    }

    /// How a DEBUG message names a statement or portal.
    pub(crate) fn shown_name(name: Option<&str>) -> &str {
        name.filter(|n| !n.is_empty()).unwrap_or("<unnamed>")
    }

    /// A statement outside any transaction has ended, and its implicit
    /// transaction with it, when `depth` statements at most are running:
    /// not one that another runs. Not a COPY FROM STDIN either, which its
    /// CopyDone or failure ends.
    pub(crate) fn xact_finish_statement(&self, depth: usize) {
        let running = self
            .statement_depth
            .load(std::sync::atomic::Ordering::Relaxed);
        if running > depth || self.transaction_handle_open() || self.copy_in_open() {
            return;
        }
        self.xact_finish();
    }

    /// Is a COPY FROM STDIN waiting for its data?
    pub(crate) fn copy_in_open(&self) -> bool {
        self.copy_in
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Records the trace, with the xids as `xids.rs` keeps them: a write
    /// is `write`.
    #[derive(Default)]
    struct Recorder {
        lines: Vec<String>,
        top: LevelXids,
        subs: Vec<LevelXids>,
        next: u64,
        cid: u32,
    }

    impl Recorder {
        fn write(&mut self) {
            for level in std::iter::once(&mut self.top).chain(&mut self.subs) {
                level.xid.get_or_insert_with(|| {
                    self.next += 1;
                    self.next
                });
            }
            self.cid += 1;
        }

        fn took(&mut self) -> Vec<String> {
            std::mem::take(&mut self.lines)
        }
    }

    impl Env for Recorder {
        fn show(&mut self, depth: usize, line: &dyn Fn(usize, &LevelXids, &str) -> String) {
            for i in 0..depth {
                let xids = if i == 0 { &self.top } else { &self.subs[i - 1] };
                self.lines.push(line(i, xids, &self.cid.to_string()));
            }
        }
        fn show_fresh(&mut self, line: &dyn Fn(usize, &LevelXids, &str) -> String) {
            self.top = LevelXids::default();
            self.subs.clear();
            self.cid = 0;
            self.lines.push(line(0, &LevelXids::default(), "0"));
        }
        fn start_sub(&mut self) {
            self.subs.push(LevelXids::default());
        }
        fn commit_sub(&mut self) {
            let Some(level) = self.subs.pop() else { return };
            let parent = self.subs.last_mut().unwrap_or(&mut self.top);
            parent.children.extend(level.xid);
            parent.children.extend(level.children);
        }
        fn messages(&self) -> String {
            "debug5".into()
        }
        fn abort_sub(&mut self, _messages: Option<&str>) {
            if let Some(level) = self.subs.last_mut() {
                level.children.clear();
            }
        }
        fn cleanup_sub(&mut self) {
            self.subs.pop();
        }
    }

    /// One client command: start, `f` as the statement, finish.
    fn command(x: &mut Xact, env: &mut Recorder, f: impl FnOnce(&mut Xact)) -> Vec<String> {
        x.start(env);
        f(x);
        x.finish(env);
        env.took()
    }

    #[test]
    fn a_statement_alone_starts_and_commits() {
        let (mut x, mut env) = (Xact::default(), Recorder::default());
        assert_eq!(
            command(&mut x, &mut env, |_| {}),
            [
                "StartTransaction(1) name: unnamed; blockState: DEFAULT; state: INPROGRESS, xid/subid/cid: 0/1/0",
                "CommitTransaction(1) name: unnamed; blockState: STARTED; state: INPROGRESS, xid/subid/cid: 0/1/0",
            ]
        );
        // A second finish of the same command is no command at all.
        x.finish(&mut env);
        assert!(env.took().is_empty());
    }

    /// Measured on PostgreSQL 15.19: `begin`, `savepoint a`, an insert,
    /// `savepoint b`, an insert, `release b`, `rollback to a`, `commit`.
    #[test]
    fn savepoints_trace_as_postgresql_traces_them() {
        let (mut x, mut env) = (Xact::default(), Recorder::default());
        command(&mut x, &mut env, Xact::begin_block);
        command(&mut x, &mut env, |x| x.define_savepoint("a"));
        env.write();
        command(&mut x, &mut env, |x| x.define_savepoint("b"));
        env.write();
        assert_eq!(
            command(&mut x, &mut env, |x| x.release_savepoint("b")),
            [
                "CommitSubTransaction(1) name: unnamed; blockState: INPROGRESS; state: INPROGRESS, xid/subid/cid: 1/1/2",
                "CommitSubTransaction(2) name: a; blockState: SUBINPROGRESS; state: INPROGRESS, xid/subid/cid: 2/2/2",
                "CommitSubTransaction(3) name: b; blockState: SUBRELEASE; state: INPROGRESS, xid/subid/cid: 3/3/2",
            ]
        );
        assert_eq!(
            command(&mut x, &mut env, |x| x.rollback_to_savepoint("a")),
            [
                "AbortSubTransaction(1) name: unnamed; blockState: INPROGRESS; state: INPROGRESS, xid/subid/cid: 1/1/2",
                "AbortSubTransaction(2) name: unnamed; blockState: SUBRESTART; state: INPROGRESS, xid/subid/cid: 2/2/2, children: 3",
                "CleanupSubTransaction(1) name: unnamed; blockState: INPROGRESS; state: INPROGRESS, xid/subid/cid: 1/1/2",
                "CleanupSubTransaction(2) name: unnamed; blockState: SUBRESTART; state: ABORT, xid/subid/cid: 2/2/2",
                "StartSubTransaction(1) name: unnamed; blockState: INPROGRESS; state: INPROGRESS, xid/subid/cid: 1/1/2",
                "StartSubTransaction(2) name: a; blockState: SUBBEGIN; state: INPROGRESS, xid/subid/cid: 0/4/2",
            ]
        );
        assert_eq!(
            command(&mut x, &mut env, Xact::end_block),
            [
                "CommitSubTransaction(1) name: unnamed; blockState: END; state: INPROGRESS, xid/subid/cid: 1/1/2",
                "CommitSubTransaction(2) name: a; blockState: SUBCOMMIT; state: INPROGRESS, xid/subid/cid: 0/4/2",
                "CommitTransaction(1) name: unnamed; blockState: END; state: INPROGRESS, xid/subid/cid: 1/1/2",
            ]
        );
    }

    /// Measured on PostgreSQL 15.19: an error inside a savepoint aborts it
    /// at once; ROLLBACK then only cleans it up.
    #[test]
    fn an_error_aborts_the_innermost_level_and_rollback_cleans_it_up() {
        let (mut x, mut env) = (Xact::default(), Recorder::default());
        command(&mut x, &mut env, Xact::begin_block);
        command(&mut x, &mut env, |x| x.define_savepoint("a"));
        x.start(&mut env);
        x.abort(&mut env);
        // The refused command after it aborts nothing more.
        x.start(&mut env);
        x.abort(&mut env);
        assert_eq!(
            env.took(),
            [
                "AbortSubTransaction(1) name: unnamed; blockState: INPROGRESS; state: INPROGRESS, xid/subid/cid: 0/1/0",
                "AbortSubTransaction(2) name: a; blockState: SUBINPROGRESS; state: INPROGRESS, xid/subid/cid: 0/2/0",
            ]
        );
        assert_eq!(
            command(&mut x, &mut env, Xact::abort_block),
            [
                "CleanupSubTransaction(1) name: unnamed; blockState: ABORT_PENDING; state: INPROGRESS, xid/subid/cid: 0/1/0",
                "CleanupSubTransaction(2) name: a; blockState: SUBABORT_END; state: ABORT, xid/subid/cid: 0/2/0",
            ]
        );
        assert_eq!(x.block(), Block::Default);
    }

    /// Measured on PostgreSQL 15.19: a block's own abort, and its ROLLBACK,
    /// trace nothing; the next block starts afresh.
    #[test]
    fn a_top_level_abort_traces_nothing() {
        let (mut x, mut env) = (Xact::default(), Recorder::default());
        command(&mut x, &mut env, Xact::begin_block);
        x.start(&mut env);
        x.abort(&mut env);
        assert_eq!(x.block(), Block::Abort);
        // COMMIT of a failed block is its rollback.
        assert!(command(&mut x, &mut env, Xact::end_block).is_empty());
        assert_eq!(x.block(), Block::Default);
        assert_eq!(command(&mut x, &mut env, Xact::begin_block).len(), 1);
    }

    /// Measured on PostgreSQL 15.19: a PL/pgSQL EXCEPTION block is an
    /// unnamed subtransaction under the statement's own transaction.
    #[test]
    fn an_exception_block_is_an_unnamed_subtransaction() {
        let (mut x, mut env) = (Xact::default(), Recorder::default());
        x.start(&mut env);
        x.begin_internal_sub(&mut env);
        env.write();
        env.took();
        x.release_current_sub(&mut env);
        x.finish(&mut env);
        assert_eq!(
            env.took(),
            [
                "CommitSubTransaction(1) name: unnamed; blockState: STARTED; state: INPROGRESS, xid/subid/cid: 1/1/1",
                "CommitSubTransaction(2) name: unnamed; blockState: SUBINPROGRESS; state: INPROGRESS, xid/subid/cid: 2/2/1",
                "CommitTransaction(1) name: unnamed; blockState: STARTED; state: INPROGRESS, xid/subid/cid: 1/1/1, children: 2",
            ]
        );
    }
}
