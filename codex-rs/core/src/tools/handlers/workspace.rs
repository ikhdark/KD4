//! Owns the record of file changes made by the sessions of one KD4 home, and what is read from it.

pub(crate) use ledger::Bridge;
pub(crate) use ledger::Edit;
pub(crate) use ledger::Left;
pub(crate) use ledger::OwnEdit;
pub(crate) use ledger::changed_by_others;
pub(crate) use ledger::changed_later_by_others;
pub(crate) use ledger::edits_after;
pub(crate) use ledger::key;
pub(crate) use ledger::position;
pub(super) use ledger::read_activity;
pub(super) use ledger::record;

pub(crate) mod changed_while_away;
pub(crate) mod edits_during_run;
pub(crate) mod failed_on_others;
mod ledger;
pub(crate) mod other_sessions;
