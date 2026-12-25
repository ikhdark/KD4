//! Owns saving a turn's outstanding records before its terminal event.

/// A turn whose record could not be saved still happened; only crash-safe
/// resumption of its final state is in doubt. Name the turn so diagnostics
/// cannot be mistaken for the persistence outcome of a queued successor.
pub(crate) fn unsaved_turn_record_warning(turn_id: &str, unsaved: &str) -> String {
    format!(
        "Turn {turn_id} ended, but its record was not durably saved: {unsaved}. Its effects stand; resuming this thread after a crash or restart may not show that turn's final state."
    )
}
