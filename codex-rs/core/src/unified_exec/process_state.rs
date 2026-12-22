use super::process_inventory::ObservationStatus;

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct ProcessState {
    pub(crate) has_exited: bool,
    pub(crate) exit_code: Option<i32>,
    pub(crate) exit_observed_at: Option<std::time::Instant>,
    pub(crate) failure_message: Option<String>,
    pub(crate) shutdown: Option<crate::tools::context::ExecShutdownStatus>,
    pub(crate) shutdown_error: Option<String>,
}

impl ProcessState {
    pub(super) fn shutdown_is_pending(&self) -> bool {
        self.shutdown.is_some_and(crate::tools::context::ExecShutdownStatus::is_pending)
    }

    pub(super) fn observation_status(&self) -> ObservationStatus {
        if !self.has_exited && self.failure_message.is_none() && !self.shutdown_is_pending() {
            ObservationStatus::Running
        } else {
            ObservationStatus::retained(self.has_exited, self.shutdown)
        }
    }

    pub(crate) fn exited(&self, exit_code: Option<i32>) -> Self {
        Self {
            has_exited: true,
            exit_code,
            exit_observed_at: Some(
                self.exit_observed_at
                    .unwrap_or_else(std::time::Instant::now),
            ),
            failure_message: self.failure_message.clone(),
            shutdown: self.shutdown,
            shutdown_error: self.shutdown_error.clone(),
        }
    }

    pub(crate) fn failed(&self, message: String) -> Self {
        Self {
            has_exited: self.has_exited,
            exit_code: self.exit_code,
            exit_observed_at: self.exit_observed_at,
            failure_message: Some(message),
            shutdown: self.shutdown,
            shutdown_error: self.shutdown_error.clone(),
        }
    }
}

