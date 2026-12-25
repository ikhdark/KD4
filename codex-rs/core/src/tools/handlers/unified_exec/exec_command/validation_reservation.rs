//! Owns reserving validation budget for a command before launch.

#[derive(serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum CargoAdmissionDecision {
    Refused,
    NoReservation,
    InterruptionRetry,
    Reserved,
}
