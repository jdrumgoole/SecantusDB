//! A statement does not see what the user code it called wrote (RP-473).
//!
//! PostgreSQL reads a statement's tables at the statement's snapshot and
//! command id: a volatile function it calls runs its own statements at
//! later command ids, so the rows they insert are invisible to the calling
//! statement and the rows they update or delete are still seen as they
//! were (`HeapTupleSatisfiesMVCC`'s `cmin >= curcid` test). Here the
//! transaction's writes are visible to all its reads at once, so the
//! storage keeps, per running statement, each row its calls wrote as it
//! was before them ([`secantus_storage::StatementViews`]) and lays those
//! rows over the statement's own reads.
//!
//! The levels follow the statements: a client statement starts with none
//! ([`PgHandler::reset_statement_views`]), each statement a function body
//! runs is one ([`StatementLevel`]), and each call of a volatile user
//! function records for the level calling it ([`ViewedCall`]).

use super::*;

impl PgHandler {
    /// A client statement starts: what an earlier one's calls wrote is no
    /// longer hidden from anything.
    pub(crate) fn reset_statement_views(&self) {
        if let Some(held) = self.undo_held() {
            held.lock().unwrap_or_else(|e| e.into_inner()).views.reset();
        }
    }
}

/// A statement a function body runs, for its duration: its reads see the
/// rows earlier statements of the body wrote, and only its own calls'
/// writes are hidden from it.
pub(crate) struct StatementLevel(Option<(secantus_storage::HeldRows, usize)>);

impl StatementLevel {
    pub(crate) fn enter(h: &PgHandler) -> Self {
        Self(h.undo_held().map(|held| {
            let token = held
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .views
                .enter_statement();
            (held, token)
        }))
    }

    /// A constraint's check, which is no read of the statement whose rows it
    /// checks: a foreign key's is a query of its trigger's, and a unique
    /// key's looks past the snapshot (`SnapshotDirty`). Both find what the
    /// statement's calls and WITH items wrote.
    pub(crate) fn checking(h: &PgHandler) -> Self {
        Self::enter(h)
    }
}

impl Drop for StatementLevel {
    fn drop(&mut self) {
        if let Some((held, token)) = self.0.take() {
            held.lock()
                .unwrap_or_else(|e| e.into_inner())
                .views
                .leave_statement(token);
        }
    }
}

/// A call of a volatile user function, for its duration: the rows it
/// writes are recorded as they were, for the calling statement's reads.
pub(crate) struct ViewedCall(Option<(secantus_storage::HeldRows, usize)>);

impl ViewedCall {
    pub(crate) fn enter(h: &PgHandler) -> Self {
        Self(h.undo_held().map(|held| {
            let token = held
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .views
                .enter_call();
            (held, token)
        }))
    }
}

impl Drop for ViewedCall {
    fn drop(&mut self) {
        if let Some((held, token)) = self.0.take() {
            held.lock()
                .unwrap_or_else(|e| e.into_inner())
                .views
                .leave_call(token);
        }
    }
}

/// A data-modifying WITH item, for its duration. Every item and the query
/// itself read in one snapshot, at one command id, so none sees another's
/// writes ("the sub-statements in WITH are executed concurrently with each
/// other and with the main query"): the item's are recorded as a call's are,
/// for the items after it and the query, and it reads its tables as they
/// were before the items written ahead of it.
pub(crate) struct WithItem(Option<(secantus_storage::HeldRows, usize)>);

impl WithItem {
    pub(crate) fn enter(h: &PgHandler) -> Self {
        Self(h.undo_held().map(|held| {
            let token = held
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .views
                .enter_with_item();
            (held, token)
        }))
    }
}

impl PgHandler {
    /// Leave out of an UPDATE's or a DELETE's `filter` over `table` the rows
    /// the statement's data-modifying WITH items wrote
    /// (`StatementViews::items_wrote`).
    pub(crate) fn leave_rows_items_wrote(&self, table: &str, filter: &mut Document) {
        let Some(held) = self.undo_held() else {
            return;
        };
        let wrote = held
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .views
            .items_wrote(self.db(), table);
        if !wrote.is_empty() {
            let own = std::mem::take(filter);
            *filter = bson::doc! { "$and": [own, { "_id": { "$nin": wrote } }] };
        }
    }
}

impl Drop for WithItem {
    fn drop(&mut self) {
        if let Some((held, token)) = self.0.take() {
            held.lock()
                .unwrap_or_else(|e| e.into_inner())
                .views
                .leave_call(token);
        }
    }
}

/// A write whose RETURNING runs subqueries, for the span of its writes:
/// PostgreSQL computes RETURNING under the statement's snapshot, so a
/// subquery there reads the table as it was before the statement wrote it
/// (RP-943). The writes are recorded as a call's are, and RETURNING,
/// projected after the guard is dropped, lays the rows as they were over
/// its reads.
pub(crate) fn hide_own_writes(
    h: &PgHandler,
    returning: Option<&secantus_pgplan::Returning>,
) -> Option<ViewedCall> {
    returning
        .is_some_and(|r| {
            r.casts
                .iter()
                .flatten()
                .any(secantus_pgplan::correlated::has_correlated)
        })
        .then(|| ViewedCall::enter(h))
}
