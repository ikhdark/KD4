//! Owns the right to start or terminate an isolate.

use std::sync::mpsc as std_mpsc;

use super::RuntimeCommand;

/// Dropping this gate before release abandons startup without evaluating user code.
pub(crate) struct RuntimeStartGate(pub(super) tokio::sync::oneshot::Sender<()>);

impl RuntimeStartGate {
    pub(crate) fn release(self) -> Result<(), String> {
        self.0
            .send(())
            .map_err(|()| "code mode runtime ended before cell admission".to_string())
    }
}

// If startup times out or its caller is cancelled after the runtime sends a handle,
// dropping the unclaimed message still terminates the isolate.
pub(super) struct StartupIsolateHandle(pub(super) Option<RuntimeTerminationHandle>);

pub(crate) struct RuntimeTerminationHandle {
    pub(super) isolate: v8::IsolateHandle,
    pub(super) command_tx: std_mpsc::Sender<RuntimeCommand>,
}

impl RuntimeTerminationHandle {
    pub(crate) fn terminate_execution(&self) -> bool {
        let terminated = self.isolate.terminate_execution();
        let _ = self.command_tx.send(RuntimeCommand::Terminate);
        terminated
    }
}

impl StartupIsolateHandle {
    #[expect(
        clippy::expect_used,
        reason = "the private startup handle is consumed exactly once"
    )]
    pub(super) fn into_inner(mut self) -> RuntimeTerminationHandle {
        self.0.take().expect("startup isolate handle")
    }
}

impl Drop for RuntimeTerminationHandle {
    fn drop(&mut self) {
        self.terminate_execution();
    }
}
