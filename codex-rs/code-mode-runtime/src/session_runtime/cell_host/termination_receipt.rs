//! Owns the durable receipt of a terminated cell.

use std::collections::HashMap;
use std::sync::Arc;

use super::pending_spill::TERMINAL_SPILL_TIMEOUT;
use super::super::CellEvent;
use super::super::OutputItem;
use super::super::RuntimeCellHost;
use super::super::SessionRuntimeDelegate;

impl<D: SessionRuntimeDelegate> RuntimeCellHost<D> {
    pub(super) async fn persist_termination(
        &self,
        event: &mut Option<Arc<CellEvent>>,
        finalized_termination: &mut Option<Arc<CellEvent>>,
    ) {
        if let Some(terminal) = &*event
            && matches!(terminal.as_ref(), CellEvent::Terminated { .. })
            && let Some(durable) = self.inner.durable_state.get().cloned()
        {
            let deadline = tokio::time::Instant::now() + TERMINAL_SPILL_TIMEOUT;
            let admission = async {
                let gate = Arc::clone(&self.inner.commit_gate).lock_owned().await;
                let values = self.inner.stored_values.lock().await.clone();
                (gate, values)
            };
            let result = match tokio::time::timeout_at(deadline, admission).await {
                Ok((gate, values)) if tokio::time::Instant::now() < deadline => {
                    let call_id = self.parent_tool_call_id.clone();
                    let cell_id = self.cell_id.to_string();
                    let terminal = Arc::clone(terminal);
                    let publication = self.inner.storage_tasks.spawn_blocking(move || {
                        let _gate = gate;
                        let expired = || "snapshot publication deadline expired before commit".into();
                        if tokio::time::Instant::now() >= deadline {
                            return Err(expired());
                        }
                        let staged = durable.stage(call_id, values, cell_id, terminal, HashMap::new())?;
                        // Gate custody permits staging, not publication. Once
                        // this decision passes, the blocking owner must settle.
                        if tokio::time::Instant::now() >= deadline {
                            return Err(expired());
                        }
                        durable.publish(staged)
                    });
                    match tokio::time::timeout_at(deadline, publication).await {
                        Ok(Ok(result)) => result,
                        result => Err(format!("{result:?}")),
                    }
                }
                _ => Err(
                    "snapshot publication admission expired; no publisher was started".to_string(),
                ),
            };
            if let Err(reason) = result {
                // Only a changed termination receipt must go back to the actor.
                // Its active permit still bounds outstanding close preparations.
                let Some(original) = event.take() else {
                    unreachable!("termination has a receipt");
                };
                let prep = {
                    let original = Arc::clone(&original);
                    self.inner.storage_tasks.spawn_blocking(move || {
                        let mut annotated = original.as_ref().clone();
                        if let CellEvent::Terminated { content_items } = &mut annotated {
                            content_items.push(OutputItem::Text { text: format!(
                                "Termination receipt durability is unconfirmed ({reason}); do not replay external effects."
                            ) });
                        }
                        Arc::new(annotated)
                    })
                };
                match prep.await {
                    Ok(receipt) => {
                        *finalized_termination = Some(Arc::clone(&receipt));
                        *event = Some(receipt);
                    }
                    Err(error) => {
                        tracing::error!(target: super::super::TRACE_TARGET, %error, "termination receipt preparation failed");
                        *event = Some(original);
                    }
                }
            }
        }
    }
}
