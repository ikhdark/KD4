//! Owns an answer kept while its evidence is recovered.

use std::sync::Arc;

use super::answer_text::ValidatedDelivery;

/// A finished answer whose delivery waited only on evidence recovery. Once the
/// evidence is recovered, a deliver cell that prints nothing delivers it
/// unchanged, so the model does not compose the same answer twice.
pub(in crate::tools::code_mode) struct RetainedDeliveryAnswer {
    pub(super) delivery: ValidatedDelivery,
    pub(super) schema: Option<Arc<crate::session::turn_context::PreparedOutputSchema>>,
    pub(super) input_activity: tokio::sync::watch::Receiver<crate::session::InputQueueActivity>,
}
