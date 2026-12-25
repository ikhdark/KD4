//! Owns what a forward scan proves about recorded items before replay.

use super::super::*;

pub(super) fn is_validation_checkpoint(accepted: &TurnContextItem, checkpoint: &TurnContextItem) -> bool {
    if checkpoint.turn_id.is_none()
        || checkpoint.validation_mode.is_none()
        || checkpoint.validation_root_turn.is_none()
        || checkpoint.validation_attempts.is_empty()
        || checkpoint.validation_attempts == accepted.validation_attempts
    {
        return false;
    }
    // Never transfer provenance to a new settings snapshot. Every other
    // field (including turn and validation owner) must still match.
    let mut expected = accepted.clone();
    expected.context_provenance = None;
    expected.validation_attempts.clone_from(&checkpoint.validation_attempts);
    &expected == checkpoint
}
