//! Owns authenticating the evidence cited by an inventory update.

pub(super) const MAX_VALIDATION_RECEIPTS: usize = 8;

pub(super) const MAX_WORKER_PROOFS: usize = codex_agent_task_store::LocalAgentTaskStore::MAX_PLAN_WORKER_PROOFS;

pub(super) const VALIDATION_RECEIPT_CONCURRENCY: usize = 2;
