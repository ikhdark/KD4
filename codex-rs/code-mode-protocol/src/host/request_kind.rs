//! Owns the classification of operation requests.

use super::message::HostRequest;

#[derive(Clone, Copy)]
pub enum RequestKind {
    OpenSession,
    Execute,
    Wait,
    Terminate,
    ShutdownSession,
}

impl From<&HostRequest> for RequestKind {
    fn from(request: &HostRequest) -> Self {
        match request {
            HostRequest::OpenSession { .. } => Self::OpenSession,
            HostRequest::Execute { .. } => Self::Execute,
            HostRequest::Wait { .. } => Self::Wait,
            HostRequest::Terminate { .. } => Self::Terminate,
            HostRequest::ShutdownSession { .. } => Self::ShutdownSession,
        }
    }
}

impl RequestKind {
    pub fn is_control(self) -> bool {
        match self {
            Self::Terminate | Self::ShutdownSession => true,
            Self::OpenSession | Self::Execute | Self::Wait => false,
        }
    }

    /// Open cancellation is handled by the client after observing admission.
    pub fn is_host_cancellable(self) -> bool {
        match self {
            Self::Execute | Self::Wait => true,
            Self::OpenSession | Self::Terminate | Self::ShutdownSession => false,
        }
    }
}
