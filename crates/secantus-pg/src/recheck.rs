//! READ COMMITTED's answer to a row another transaction changed while a
//! statement waited for it (`EvalPlanQual`): the statement runs again seeing
//! what it saw when it started, but for the rows it waited for, which it
//! reads in their newest version ([`secantus_storage::statement_recheck`]).
//! A row committed meanwhile is not touched, whether it was inserted or only
//! came to match.

use super::*;
use secantus_storage::statement_recheck as storage_recheck;

/// Rows of user tables are logged as they are committed, for a statement that
/// waits: the catalogs are read as they are now.
pub(crate) fn logged(_db: &str, coll: &str) -> bool {
    !coll.starts_with("__")
}

/// What one attempt of a statement recorded for the savepoints around it.
/// The records of one that is run again are dropped with its writes: a
/// ROLLBACK TO would otherwise put back a row as it was before another
/// session changed it.
pub(crate) struct Attempt(Option<(secantus_storage::HeldRows, u64)>);

impl Attempt {
    fn journal<T>(&self, f: impl FnOnce(&mut secantus_storage::UndoJournal, u64) -> T) {
        if let Some((held, id)) = &self.0 {
            f(
                &mut held.lock().unwrap_or_else(|e| e.into_inner()).undo,
                *id,
            );
        }
    }

    /// Its writes are gone, and it is made again.
    pub(crate) fn again(&self) {
        self.journal(|undo, id| undo.rollback_to(id));
    }
}

impl Drop for Attempt {
    fn drop(&mut self) {
        self.journal(|undo, id| undo.release(id));
    }
}

impl PgHandler {
    /// A statement is about to run at READ COMMITTED in the transaction whose
    /// rows are `held`.
    pub(crate) fn open_attempt(&self, held: secantus_storage::HeldRows) -> Attempt {
        let mut h = held.lock().unwrap_or_else(|e| e.into_inner());
        if h.one_snapshot || !h.undo.is_open() {
            return Attempt(None);
        }
        let id = NEXT_UNDO_FRAME.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        h.undo.open(id);
        drop(h);
        Attempt(Some((held, id)))
    }

    /// Wait for the transaction holding the row the statement in `handle`
    /// just collided on: the row, and whether there was anybody to wait for
    /// ([`Self::wait_for_row_holder`]). A statement that chose a row in an
    /// older version than the newest only has to look again.
    pub(crate) fn wait_for_row(
        &self,
        handle: &UserTransactionHandle,
        poll: &mut dyn FnMut() -> PgWireResult<()>,
    ) -> PgWireResult<(Option<secantus_storage::WrittenRow>, bool)> {
        if storage_recheck::rechecks_pending() {
            return Ok((None, true));
        }
        let arbiter = row_waits::take_arbiter_wait();
        if arbiter == Some(row_waits::ArbiterWait::Stale) {
            return Ok((None, true));
        }
        let target = secantus_storage::last_row_written();
        if let Some(t) = &target {
            handle.release_row(t);
        }
        let waited = self.wait_for_row_holder(target.as_ref(), poll)?;
        Ok((target.filter(|_| arbiter.is_none()), waited))
    }

    /// Put a new transaction under a READ COMMITTED statement that has waited
    /// for `missed` and had written nothing before it.
    pub(crate) fn continue_statement(
        &self,
        handle: &mut UserTransactionHandle,
        missed: Option<&secantus_storage::WrittenRow>,
    ) -> PgWireResult<()> {
        handle.keep_statement_view(missed);
        let new = self.open_transaction_handle()?;
        self.storage
            .continue_statement(handle, new)
            .map_err(|e| Self::storage_err("could not go on after a wait", e))
    }

    /// The rows of `table` an UPDATE or DELETE has chosen by `filter`: those a
    /// statement that waited sees in an older version than the newest are
    /// looked at again before anything is checked or fired for them.
    pub(crate) fn recheck_chosen(&self, table: &str, filter: &Document) -> PgWireResult<()> {
        self.storage
            .check_chosen_newest(self.db(), table, filter)
            .map_err(|e| Self::storage_err("could not look at a row again", e))
    }

    /// A `FOR UPDATE` over a join has met a row it must look at again: its row
    /// marks are all taken before the join is tested on the newest versions
    /// (`ExecLockRows`), so every row behind `docs` is read as it is now.
    pub(crate) fn recheck_joined(
        &self,
        targets: &[secantus_pgplan::LockTarget],
        docs: &[Document],
    ) -> PgWireResult<()> {
        for t in targets {
            for row in self.lock_target_rows(t, docs)? {
                if let Some(id) = stored_row_id(&row) {
                    self.storage
                        .recheck_too(self.db(), &t.table, &id)
                        .map_err(|e| Self::storage_err("could not look at a row again", e))?;
                }
            }
        }
        Ok(())
    }

    /// The rows of `table` are about to have what references them changed,
    /// which this server does before it writes them. PostgreSQL locks each
    /// first, so one another transaction holds is waited for here: with its
    /// referencing rows taken already, the two would wait for each other.
    pub(crate) fn wait_before_referencing<'a>(
        &self,
        table: &str,
        rows: impl Iterator<Item = &'a Document>,
        strength: secantus_pgplan::RowLockStrength,
    ) -> PgWireResult<()> {
        if !self.read_committed_now() || !self.storage.in_user_txn() {
            return Ok(());
        }
        let pid = self.backend_pid.load(std::sync::atomic::Ordering::Relaxed);
        for row in rows {
            let Some(id) = stored_row_id(row) else {
                continue;
            };
            let held = self
                .storage
                .row_of_id(self.db(), table, &id)
                .map_err(|e| Self::storage_err("could not find a row", e))?
                .filter(|r| !row_waits::holders_in_mode(r, pid, strength).is_empty());
            if let Some(held) = held {
                secantus_storage::set_last_row(held);
                row_waits::set_wait_strength(strength);
                return Err(Self::serialization_failure());
            }
        }
        Ok(())
    }

    /// `ON CONFLICT DO NOTHING` has found `existing` holding the key of the row
    /// it proposes; `still` says of a newer version whether it holds it too.
    /// PostgreSQL looks with a dirty snapshot and waits for a transaction that
    /// has changed the row, since the key may be free when it ends
    /// (`check_exclusion_or_unique_constraint`). With one snapshot to the end
    /// of the transaction, the row must also be as that snapshot sees it
    /// (`ExecCheckTupleVisible`).
    pub(crate) fn conflicting_row_stays(
        &self,
        table: &str,
        existing: &Document,
        still: impl Fn(&Document) -> PgWireResult<bool>,
    ) -> PgWireResult<()> {
        if !self.storage.in_user_txn() {
            return Ok(());
        }
        // Looked at in this order throughout: a holder that commits in between
        // is then either still seen or its version is there.
        let pid = self.backend_pid.load(std::sync::atomic::Ordering::Relaxed);
        if !row_waits::others_hold_rows_of(pid, self.db(), table)
            && self
                .storage
                .unchanged_since_snapshot(self.db(), table)
                .map_err(|e| Self::storage_err("could not read a row", e))?
        {
            return Ok(());
        }
        let Some(id) = stored_row_id(existing) else {
            return Ok(());
        };
        let Some(row) = self
            .storage
            .row_of_id(self.db(), table, &id)
            .map_err(|e| Self::storage_err("could not find a row", e))?
        else {
            return Ok(());
        };
        if !row_waits::holders_in_mode(&row, pid, row_waits::Want::Outcome).is_empty()
            || self.storage.prepared_changes(&row)
        {
            secantus_storage::set_unwritten_conflict(row);
            row_waits::set_wait_strength(row_waits::Want::Outcome);
            return Err(Self::serialization_failure());
        }
        let stays = match self
            .storage
            .row_since_snapshot(&row)
            .map_err(|e| Self::storage_err("could not read a row", e))?
        {
            storage_recheck::RowSince::Same => true,
            _ if !self.read_committed_now() => false,
            storage_recheck::RowSince::Gone => false,
            storage_recheck::RowSince::Changed(now) => still(
                &decode_doc(&now).map_err(|e| Self::storage_err("could not decode a row", e))?,
            )?,
        };
        if stays {
            return Ok(());
        }
        secantus_storage::forget_unwritten_conflict();
        row_waits::set_arbiter_wait(Some(row_waits::ArbiterWait::Stale));
        Err(Self::serialization_failure())
    }

    /// `f` with the transaction the session's statements run in: the one
    /// running on this thread, else the block's.
    fn with_open_handle<T>(&self, f: impl FnOnce(&mut UserTransactionHandle) -> T) -> Option<T> {
        if self.storage.in_user_txn() {
            return self.storage.with_active_handle(f);
        }
        let mut guard = self.txn.try_lock().ok()?;
        guard.as_mut().map(f)
    }

    /// Run `f`, one statement of a function's or DO block's body, at READ
    /// COMMITTED. One that has to wait for a row is run again by itself, as in
    /// PostgreSQL: the statements before it stand, and no EXCEPTION block sees
    /// an error.
    pub(crate) fn following_rows<T>(
        &self,
        f: impl Fn() -> Result<T, plpgsql_fn::PlError>,
    ) -> Result<T, plpgsql_fn::PlError> {
        // A MERGE's writes are one statement, run again whole.
        if merge::merging() {
            return f();
        }
        let outside = !self.storage.in_user_txn();
        let own_snapshot = self.storage.enter_inner_statement();
        let out = self.run_following(
            f,
            |e| {
                (
                    e.sqlstate.clone(),
                    e.message.clone(),
                    Self::raised(e.context.as_deref()),
                )
            },
            |e| pl_error(&e),
        );
        drop(own_snapshot);
        if outside {
            self.with_open_handle(UserTransactionHandle::end_statement_views);
        }
        out
    }

    /// Run `f`, a data-modifying WITH item, as [`Self::following_rows`] does:
    /// it reads in the snapshot of the statement it is part of.
    pub(crate) fn with_item_following_rows<T>(
        &self,
        f: impl Fn() -> PgWireResult<T>,
    ) -> PgWireResult<T> {
        if !self.storage.in_user_txn() || !self.read_committed_now() || merge::merging() {
            return f();
        }
        let parts = |e: &PgWireError| match e {
            PgWireError::UserError(info) => (
                info.code.clone(),
                info.message.clone(),
                Self::raised(info.where_context.as_deref()),
            ),
            _ => Default::default(),
        };
        self.run_following(f, parts, |e| e)
    }

    /// Run `f` until it no longer collides with another transaction's write,
    /// in the transaction open now with what it has written before. `parts`
    /// gives an error's SQLSTATE and message, and whether a RAISE made it.
    fn run_following<T, E>(
        &self,
        f: impl Fn() -> Result<T, E>,
        parts: impl Fn(&E) -> (String, String, bool),
        wrap: impl Fn(PgWireError) -> E,
    ) -> Result<T, E> {
        let Some((start, locks, held)) = self.with_open_handle(|h| {
            // Of the running statement, what it has written so far counts.
            (
                self.storage
                    .active_write_set_len()
                    .unwrap_or_else(|| h.write_set_len()),
                self.storage
                    .active_locked_len()
                    .unwrap_or_else(|| h.locked_len()),
                h.held_rows(),
            )
        }) else {
            return f();
        };
        let attempt = self.open_attempt(held);
        storage_recheck::forget_rechecks();
        let mut poll = self.lock_wait_poll();
        let mut delay = std::time::Duration::from_millis(2);
        loop {
            let out = f();
            let Err(e) = &out else { return out };
            let (code, message, raised) = parts(e);
            if code != "40001"
                || message != Self::CONCURRENT_UPDATE
                || raised
                || !(storage_recheck::rechecks_pending()
                    || row_waits::arbiter_wait().is_some()
                    || secantus_storage::last_row_written().is_some())
            {
                return out;
            }
            match self.follow_row(start, locks, &mut poll, &mut delay) {
                Ok(true) => attempt.again(),
                Ok(false) => return out,
                Err(e) => return Err(wrap(e)),
            }
        }
    }

    /// Wait for the row the running statement of a body collided on and move
    /// the transaction to a newer snapshot, with its first `start` writes and
    /// `locks` row locks. `false`: it cannot be moved.
    fn follow_row(
        &self,
        start: usize,
        locks: usize,
        poll: &mut dyn FnMut() -> PgWireResult<()>,
        delay: &mut std::time::Duration,
    ) -> PgWireResult<bool> {
        let rechecks = storage_recheck::rechecks_pending();
        let arbiter = row_waits::take_arbiter_wait().filter(|_| !rechecks);
        let (missed, waited) = if rechecks || arbiter == Some(row_waits::ArbiterWait::Stale) {
            (None, true)
        } else {
            let target = secantus_storage::last_row_written();
            if let Some(t) = &target {
                self.with_open_handle(|h| h.release_row(t));
            }
            let waited = self.wait_for_row_holder(target.as_ref(), poll)?;
            (target.filter(|_| arbiter.is_none()), waited)
        };
        if !waited {
            poll()?;
            blocking_wait(|| std::thread::sleep(*delay));
            *delay = (*delay * 2).min(std::time::Duration::from_millis(20));
        }
        self.with_open_handle(|h| h.keep_statement_view(missed.as_ref()));
        let keep = |i: usize, _: &Document| i < start;
        let moved = if self.storage.in_user_txn() {
            self.storage
                .rebase_active_transaction_to(&keep, locks, false)
        } else {
            self.with_open_handle(|h| {
                self.storage
                    .rebase_user_transaction_to(h, &keep, locks, None)
            })
            .unwrap_or(Ok(false))
        };
        moved.map_err(|e| {
            eprintln!("secantusd-pg: could not move a transaction to a new snapshot: {e}");
            Self::serialization_failure()
        })
    }
}
