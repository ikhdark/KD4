//! Negotiation, framed I/O and shutdown of one host connection.

use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use anyhow::Result;
use codex_code_mode_protocol::host::CapabilitySet;
use codex_code_mode_protocol::host::ClientToHost;
use codex_code_mode_protocol::host::FramedReader;
use codex_code_mode_protocol::host::FramedWriter;
use codex_code_mode_protocol::host::HandshakeRejectReason;
use codex_code_mode_protocol::host::HostHello;
use codex_code_mode_protocol::host::HostRequest;
use codex_code_mode_protocol::host::HostToClient;
use codex_code_mode_protocol::host::ProtocolVersion;
use codex_code_mode_protocol::host::SupportedProtocolVersions;
use tokio::io::AsyncRead;
use tokio::io::AsyncWrite;
use tokio::sync::mpsc;

use super::OUTGOING_FRAME_CAPACITY;
use super::dispatch::HostState;
use super::peer;
use super::peer::HostPeer;

const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

/// Runs one code-mode host connection over an ordered input/output pair.
pub(super) async fn run<R, W>(reader: R, writer: W) -> Result<()>
where
    R: AsyncRead + Send + Unpin + 'static,
    W: AsyncWrite + Send + Unpin + 'static,
{
    let mut reader = FramedReader::new(reader);
    let mut writer = FramedWriter::new(writer);
    let Some(capabilities) = negotiate(&mut reader, &mut writer).await? else {
        return Ok(());
    };

    let (outgoing_tx, mut outgoing_rx) =
        mpsc::channel::<peer::OutgoingFrame>(OUTGOING_FRAME_CAPACITY);
    let causal_capability = codex_code_mode_protocol::host::Capability::new(
        codex_code_mode_protocol::host::CAUSAL_INPUTS_CAPABILITY,
    )?;
    let join_capability = codex_code_mode_protocol::host::Capability::new(
        codex_code_mode_protocol::host::NESTED_PARENT_JOIN_CAPABILITY,
    )?;
    let output_attribution = codex_code_mode_protocol::host::Capability::new(
        codex_code_mode_protocol::OUTPUT_ATTRIBUTION_CAPABILITY,
    )?;
    let peer = Arc::new(HostPeer::new(
        outgoing_tx,
        capabilities.contains(&causal_capability),
        capabilities.contains(&join_capability),
        capabilities.contains(&output_attribution),
    ));
    let state = Arc::new(HostState::new(Arc::clone(&peer)));
    let writer_disconnected = peer.disconnection_token();
    let writer_task = tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = writer_disconnected.cancelled() => return Ok::<(), anyhow::Error>(()),
                frame = outgoing_rx.recv() => {
                    let Some(frame) = frame else {
                        return Ok(());
                    };
                    // Cancellation is terminal: never resume a partially written frame.
                    let result = tokio::select! {
                        _ = writer_disconnected.cancelled() => return Ok(()),
                        result = writer.write_frame(&frame.frame) => result,
                    };
                    if let Err(err) = result {
                        return Err(
                            anyhow::Error::new(err)
                                .context("failed to write code-mode host message")
                        );
                    }
                }
            }
        }
    });
    let writer_abort = writer_task.abort_handle();
    let writer_peer = Arc::clone(&peer);
    let mut writer_supervisor = tokio::spawn(async move {
        match writer_task.await {
            Ok(Ok(())) if !writer_peer.is_disconnected() => {
                writer_peer.fail("code-mode writer task exited unexpectedly".to_string());
            }
            Ok(Ok(())) => {}
            Ok(Err(err)) => {
                writer_peer.fail(format!("code-mode writer task failed: {err:#}"));
            }
            Err(err) => {
                writer_peer.fail(format!("code-mode writer task failed: {err}"));
            }
        }
    });

    let input_result = async {
        loop {
            let message = tokio::select! {
                _ = peer.disconnected() => break,
                message = reader.read::<ClientToHost>() => message
                    .context("failed to read code-mode client message")?,
            };
            let Some(message) = message else {
                break;
            };
            match message {
                ClientToHost::ClientHello(_) => {
                    anyhow::bail!("received a second code-mode client hello");
                }
                ClientToHost::Request { id, request } => {
                    state.spawn_request(id, request)?;
                }
                ClientToHost::CancelRequest { id } => {
                    state.cancel_request(id);
                }
                ClientToHost::DelegateResponse { id, result } => {
                    peer.complete(id, result.into_result()).await;
                }
                ClientToHost::DelegateTimeoutPause { id, paused } => {
                    let capability = codex_code_mode_protocol::host::Capability::new(
                        codex_code_mode_protocol::host::TIMEOUT_PAUSE_CAPABILITY,
                    )?;
                    anyhow::ensure!(capabilities.contains(&capability), "unnegotiated timeout pause");
                    peer.pause_delegate_timeout(id, paused);
                }
            }
        }
        Ok::<(), anyhow::Error>(())
    }
    .await;

    peer.disconnect();
    if tokio::time::timeout(SHUTDOWN_TIMEOUT, state.disconnect())
        .await
        .is_err()
    {
        peer.fail("timed out shutting down code-mode host state".to_string());
    }
    drop(state);
    match tokio::time::timeout(SHUTDOWN_TIMEOUT, &mut writer_supervisor).await {
        Ok(result) => result.context("code-mode writer supervisor task failed")?,
        Err(err) => {
            writer_abort.abort();
            writer_supervisor
                .await
                .context("code-mode writer supervisor task failed")?;
            return Err(err).context("timed out supervising code-mode writer task");
        }
    }
    let failure = peer.failure();
    drop(peer);
    input_result?;
    if let Some(failure) = failure {
        anyhow::bail!(failure);
    }
    Ok(())
}

async fn negotiate<R, W>(reader: &mut FramedReader<R>, writer: &mut FramedWriter<W>) -> Result<Option<CapabilitySet>>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let Some(first_message) = reader
        .read::<ClientToHost>()
        .await
        .context("failed to read code-mode client hello")?
    else {
        return Ok(None);
    };
    let ClientToHost::ClientHello(client_hello) = first_message else {
        writer
            .write(&HostToClient::HandshakeRejected {
                reason: HandshakeRejectReason::InvalidHello {
                    message: "first message must be connection/hello".to_string(),
                },
            })
            .await
            .context("failed to reject invalid code-mode client hello")?;
        return Ok(None);
    };

    let supported_versions = SupportedProtocolVersions::try_new([ProtocolVersion::V1])?;
    if !client_hello
        .supported_versions()
        .contains(ProtocolVersion::V1)
    {
        writer
            .write(&HostToClient::HandshakeRejected {
                reason: HandshakeRejectReason::NoCompatibleVersion { supported_versions },
            })
            .await
            .context("failed to reject incompatible code-mode client")?;
        return Ok(None);
    }

    let catalog_capability = codex_code_mode_protocol::host::Capability::new(
        codex_code_mode_protocol::host::TOOL_CATALOG_CAPABILITY,
    )?;
    let state_capability = codex_code_mode_protocol::host::Capability::new(
        codex_code_mode_protocol::host::NAMED_STATE_CAPABILITY,
    )?;
    let receipt_capability = codex_code_mode_protocol::host::Capability::new(
        codex_code_mode_protocol::host::RECEIPT_RECOVERY_CAPABILITY,
    )?;
    let causal_capability = codex_code_mode_protocol::host::Capability::new(
        codex_code_mode_protocol::host::CAUSAL_INPUTS_CAPABILITY,
    )?;
    let supported_capabilities = CapabilitySet::try_new([
        catalog_capability, state_capability, receipt_capability, causal_capability,
        codex_code_mode_protocol::host::Capability::new(
            codex_code_mode_protocol::host::NESTED_PARENT_JOIN_CAPABILITY,
        )?,
        codex_code_mode_protocol::host::Capability::new(HostRequest::INTERRUPT_CAUSE_CAPABILITY)?,
        codex_code_mode_protocol::host::Capability::new(
            codex_code_mode_protocol::OUTPUT_ATTRIBUTION_CAPABILITY,
        )?,
        codex_code_mode_protocol::host::Capability::new(
            codex_code_mode_protocol::host::TIMEOUT_PAUSE_CAPABILITY,
        )?,
    ])?;
    if let Some(capability) = client_hello
        .required_capabilities()
        .iter()
        .find(|capability| !supported_capabilities.contains(capability))
    {
        writer
            .write(&HostToClient::HandshakeRejected {
                reason: HandshakeRejectReason::MissingRequiredCapability {
                    capability: capability.clone(),
                },
            })
            .await
            .context("failed to reject unsupported code-mode capability")?;
        return Ok(None);
    }

    let host_capabilities = CapabilitySet::try_new(
        supported_capabilities
            .iter()
            .filter(|capability| {
                client_hello.required_capabilities().contains(capability)
                    || client_hello.optional_capabilities().contains(capability)
            })
            .cloned(),
    )?;
    writer
        .write(&HostToClient::HostHello(HostHello::new(
            ProtocolVersion::V1,
            host_capabilities.clone(),
        )))
        .await
        .context("failed to write code-mode host hello")?;
    Ok(Some(host_capabilities))
}
