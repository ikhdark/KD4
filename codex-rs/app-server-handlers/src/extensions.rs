use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use codex_app_server_protocol_types::ServerNotification;
use codex_app_server_protocol_types::WarningNotification;
use codex_builtin_extensions::BuiltinExtensionDependencies;
use codex_builtin_extensions::install_builtin_extensions;
use codex_core::config::Config;
use codex_extension_api::ExtensionEventSink;
use codex_extension_api::ExtensionRegistry;
use codex_extension_api::ExtensionRegistryBuilder;
use codex_protocol::ThreadId;
use codex_protocol::protocol::Event;
use codex_protocol::protocol::EventMsg;
use tokio::sync::Notify;
use tokio::sync::mpsc;
use tokio::sync::mpsc::error::TrySendError;

use crate::outgoing_message::OutgoingMessageSender;

pub(crate) fn thread_extensions(
    event_sink: Arc<dyn ExtensionEventSink>,
    dependencies: BuiltinExtensionDependencies,
) -> Arc<ExtensionRegistry<Config>> {
    let mut builder = ExtensionRegistryBuilder::<Config>::with_event_sink(event_sink);
    install_builtin_extensions(&mut builder, dependencies);
    Arc::new(builder.build())
}

pub(crate) fn app_server_extension_event_sink(
    outgoing: Arc<OutgoingMessageSender>,
    thread_state_manager: crate::thread_state::ThreadStateManager,
) -> Arc<dyn ExtensionEventSink> {
    // Extension callbacks are synchronous. One bounded relay performs the
    // asynchronous subscriber lookup; never spawn one task per warning.
    let (warnings, mut pending) = mpsc::channel::<(ThreadId, ServerNotification)>(32);
    let loss = Arc::new(WarningRelayLoss::default());
    let relay_loss = Arc::clone(&loss);
    let outgoing = Arc::downgrade(&outgoing);
    tokio::spawn(async move {
        loop {
            // Report loss only to server diagnostics: an empty recipient
            // list in the notification sender would make it a broadcast.
            relay_loss.report_overflow();
            let (thread_id, notification) = tokio::select! {
                biased;
                entry = pending.recv() => match entry {
                    Some(entry) => entry,
                    None => break,
                },
                _ = relay_loss.wake.notified() => continue,
            };
            let Some(outgoing) = outgoing.upgrade() else {
                break;
            };
            let recipients = thread_state_manager.subscribed_connection_ids(thread_id).await;
            if !recipients.is_empty() {
                outgoing.send_server_notification_to_connections(&recipients, notification).await;
            }
        }
        pending.close();
        relay_loss.report_overflow();
    });
    Arc::new(AppServerExtensionEventSink { warnings, loss })
}

#[derive(Default)]
struct WarningRelayLoss {
    overflow: AtomicU64,
    wake: Notify,
    closed_reported: AtomicBool,
}

impl WarningRelayLoss {
    fn record_overflow(&self) {
        let previous = self.overflow.try_update(
            Ordering::Relaxed,
            Ordering::Relaxed,
            |count| Some(count.saturating_add(1)),
        );
        if previous == Ok(0) {
            // A producer can observe a full queue and report only after
            // the relay drains it. Wake an otherwise idle receiver too.
            self.wake.notify_one();
        }
    }

    fn report_overflow(&self) {
        let dropped = self.overflow.swap(0, Ordering::Relaxed);
        if dropped != 0 {
            tracing::warn!(dropped, "extension warning relay overflowed");
        }
    }
}

struct AppServerExtensionEventSink {
    warnings: mpsc::Sender<(ThreadId, ServerNotification)>,
    loss: Arc<WarningRelayLoss>,
}

impl ExtensionEventSink for AppServerExtensionEventSink {
    fn emit_for_thread(&self, thread_id: ThreadId, event: Event) {
        match event.msg {
            EventMsg::Warning(warning) => {
                let identity = codex_protocol::timing::client_probe::enabled().then(|| (
                    codex_protocol::timing::client_probe::key(&thread_id.to_string()),
                    codex_protocol::timing::client_probe::key(&warning.message),
                ));
                let accepted = match self.warnings.try_reserve() {
                    Ok(permit) => {
                        permit.send((
                            thread_id,
                            ServerNotification::Warning(WarningNotification {
                                thread_id: Some(thread_id.to_string()),
                                message: warning.message,
                            }),
                        ));
                        true
                    }
                    Err(TrySendError::Full(())) => {
                        self.loss.record_overflow();
                        false
                    }
                    Err(TrySendError::Closed(())) => {
                        if !self.loss.closed_reported.swap(true, Ordering::Relaxed) {
                            tracing::warn!("extension warning relay is closed");
                        }
                        false
                    }
                };
                if let Some((thread, message)) = identity {
                    codex_protocol::timing::client_probe::record(120, 0, thread, 0, message,
                        [u64::from(accepted), 0, 0, 0]);
                }
            }
            _ => self.emit(event),
        }
    }

    fn emit(&self, event: Event) {
        tracing::debug!(event_id = %event.id, msg = ?event.msg, "dropping unsupported extension event");
    }
}

