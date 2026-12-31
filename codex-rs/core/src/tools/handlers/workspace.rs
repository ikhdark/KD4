//! Owns the record of file changes made by the sessions of one KD4 home, and what is read from it.

pub(crate) use ledger::Bridge;
pub(crate) use ledger::Left;
pub(crate) use ledger::OwnEdit;
pub(crate) use ledger::changed_by_others;
pub(crate) use ledger::changed_later_by_others;
pub(super) use ledger::read_activity;
pub(super) use ledger::record;

pub(crate) mod edits_during_run;
mod ledger;
