//! The hello and both frame pumps share the original buffered streams.
//! A partial frame retires the connection; neither pump restarts it.

use codex_code_mode_protocol::OUTPUT_ATTRIBUTION_CAPABILITY;
use codex_code_mode_protocol::host::CapabilitySet;
use codex_code_mode_protocol::host::ClientHello;
use codex_code_mode_protocol::host::ClientToHost;
use codex_code_mode_protocol::host::FramedReader;
use codex_code_mode_protocol::host::FramedWriter;
use codex_code_mode_protocol::host::HostRequest;
use codex_code_mode_protocol::host::HostToClient;
use codex_code_mode_protocol::host::ProtocolVersion;
use codex_code_mode_protocol::host::SupportedProtocolVersions;
use tokio::io::AsyncRead;
use tokio::io::AsyncWrite;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::driver::DriverEvent;
use super::driver::DriverOutgoingFrame;

pub(super) struct NegotiatedCapabilities {
    pub(super) tool_catalog_references: bool,
    pub(super) named_state_snapshots: bool,
    pub(super) receipt_recovery: bool,
    pub(super) timeout_pause: bool,
    pub(super) interrupt_cause_supported: bool,
    pub(super) nested_parent_join: bool,
}

pub(super) async fn negotiate<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
    reader: &mut FramedReader<R>,
    writer: &mut FramedWriter<W>,
) -> Result<NegotiatedCapabilities, String> {
    let catalog_capability = codex_code_mode_protocol::host::Capability::new(
        codex_code_mode_protocol::host::TOOL_CATALOG_CAPABILITY,
    )
    .map_err(|error| error.to_string())?;
    let state_capability = codex_code_mode_protocol::host::Capability::new(
        codex_code_mode_protocol::host::NAMED_STATE_CAPABILITY,
    )
    .map_err(|error| error.to_string())?;
    let receipt_capability = codex_code_mode_protocol::host::Capability::new(
        codex_code_mode_protocol::host::RECEIPT_RECOVERY_CAPABILITY,
    )
    .map_err(|error| error.to_string())?;
    let interrupt_capability =
        codex_code_mode_protocol::host::Capability::new(HostRequest::INTERRUPT_CAUSE_CAPABILITY)
            .map_err(|error| error.to_string())?;
    let nested_join_capability = codex_code_mode_protocol::host::Capability::new(
        codex_code_mode_protocol::host::NESTED_PARENT_JOIN_CAPABILITY,
    ).map_err(|error| error.to_string())?;
    let hello = ClientHello::new(
        // Timeout pause is optional so older matched hosts remain usable.
        SupportedProtocolVersions::try_new([ProtocolVersion::V1])
            .map_err(|err| err.to_string())?,
        CapabilitySet::empty(),
        CapabilitySet::try_new([
            catalog_capability.clone(),
            state_capability.clone(),
            receipt_capability.clone(),
            interrupt_capability.clone(),
            nested_join_capability.clone(),
            codex_code_mode_protocol::host::Capability::new(OUTPUT_ATTRIBUTION_CAPABILITY)
                .map_err(|error| error.to_string())?,
            codex_code_mode_protocol::host::Capability::new(
                codex_code_mode_protocol::host::TIMEOUT_PAUSE_CAPABILITY,
            ).map_err(|error| error.to_string())?,
            codex_code_mode_protocol::host::Capability::new(
                codex_code_mode_protocol::host::CAUSAL_INPUTS_CAPABILITY,
            ).map_err(|error| error.to_string())?,
        ])
        .map_err(|error| error.to_string())?,
    )
    .map_err(|err| err.to_string())?;
    writer
        .write(&ClientToHost::ClientHello(hello))
        .await
        .map_err(|err| format!("failed to write code-mode host hello: {err}"))?;
    match reader
        .read::<HostToClient>()
        .await
        .map_err(|err| format!("failed to read code-mode host hello: {err}"))?
    {
        Some(HostToClient::HostHello(hello))
            if hello.selected_version() == ProtocolVersion::V1 =>
        {
            Ok(NegotiatedCapabilities {
                tool_catalog_references: hello.capabilities().contains(&catalog_capability),
                named_state_snapshots: hello.capabilities().contains(&state_capability),
                receipt_recovery: hello.capabilities().contains(&receipt_capability),
                timeout_pause: hello.capabilities().contains(&codex_code_mode_protocol::host::Capability::new(
                    codex_code_mode_protocol::host::TIMEOUT_PAUSE_CAPABILITY,
                ).map_err(|error| error.to_string())?),
                interrupt_cause_supported: hello.capabilities().contains(&interrupt_capability),
                nested_parent_join: hello.capabilities().contains(&nested_join_capability),
            })
        }
        Some(HostToClient::HandshakeRejected { reason }) => {
            Err(format!("code-mode host rejected the handshake: {reason:?}"))
        }
        Some(message) => Err(format!(
            "code-mode host returned an invalid handshake response: {message:?}"
        )),
        None => Err("code-mode host exited during handshake".to_string()),
    }
}

pub(super) async fn drive_reader<R: AsyncRead + Unpin>(
    mut reader: FramedReader<R>,
    events: mpsc::Sender<DriverEvent>,
    cancellation: CancellationToken,
) -> Result<(), String> {
    loop {
        let message = tokio::select! {
            biased;
            _ = cancellation.cancelled() => return Ok(()),
            result = reader.read::<HostToClient>() => result,
        };
        let message = match message {
            Ok(Some(message)) => message,
            Ok(None) => return Err("code-mode host closed its stdout".to_string()),
            Err(err) => return Err(format!("failed to read code-mode host message: {err}")),
        };
        tokio::select! {
            biased;
            // Teardown must not depend on space in the driver's event queue.
            // Its failure path owns notification of every pending operation.
            _ = cancellation.cancelled() => return Ok(()),
            result = events.send(DriverEvent::HostMessage(Box::new(message))) => {
                result.map_err(|_| "code-mode connection driver closed".to_string())?;
            }
        }
    }
}

pub(super) async fn drive_writer<W: tokio::io::AsyncWrite + Unpin>(
    mut writer: FramedWriter<W>,
    mut frames: mpsc::Receiver<DriverOutgoingFrame>,
    cancellation: CancellationToken,
) -> Result<(), String> {
    loop {
        let frame = tokio::select! {
            biased;
            _ = cancellation.cancelled() => return Ok(()),
            frame = frames.recv() => frame.ok_or_else(|| "code-mode host outgoing stream closed".to_string())?,
        };
        tokio::select! {
            biased;
            // A partial frame cannot be resumed on this stream. Cancellation
            // retires the entire connection; drop the writer, never replay it.
            _ = cancellation.cancelled() => return Ok(()),
            result = writer.write_frame(&frame.frame) => {
                result.map_err(|err| format!("failed to write code-mode host message: {err}"))?;
            }
        }
    }
}
