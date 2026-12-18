use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use codex_code_mode_protocol::FunctionCallOutputContentItem;
use codex_code_mode_protocol::host::MAX_FRAME_BYTES;

use super::JsonByteCounter;
use super::RuntimeEvent;
use super::RuntimeState;

/// Frame room for everything a runtime response carries besides its content
/// items: envelope, cell ID, bounded error text (escaping can grow it
/// sixfold), and output-loss counters.
const RUNTIME_RESPONSE_FRAME_RESERVE: usize = 1024 * 1024;
/// Content one cell may buffer, measured as its JSON encoding, so any
/// response assembled from admitted output fits one host IPC frame.
pub(crate) const MAX_BUFFERED_OUTPUT_BYTES: usize =
    MAX_FRAME_BYTES - RUNTIME_RESPONSE_FRAME_RESERVE;
const _: () = assert!(MAX_BUFFERED_OUTPUT_BYTES == 63 * 1024 * 1024);
const OUTPUT_LIMIT_MESSAGE: &str = "Code mode output was truncated because the cell's buffered output exceeded its 63 MiB encoded limit.";
/// Encoded size of an empty text item plus its array separator: the least any
/// text output adds to the buffered budget beyond its raw bytes.
const TEXT_ITEM_ENCODING_OVERHEAD: usize = r#"{"type":"input_text","text":""}"#.len() + 1;

pub(crate) struct OutputAdmission {
    state: Mutex<OutputAdmissionState>,
    max_bytes: usize,
    yield_pending: AtomicBool,
}

struct OutputAdmissionState {
    admitted_bytes: usize,
    overflow_reported: bool,
    output_loss: codex_code_mode_protocol::OutputLoss,
}

impl OutputAdmission {
    pub(crate) fn new(max_bytes: usize) -> Self {
        Self {
            state: Mutex::new(OutputAdmissionState {
                admitted_bytes: 0,
                overflow_reported: false,
                output_loss: codex_code_mode_protocol::OutputLoss::default(),
            }),
            max_bytes,
            yield_pending: AtomicBool::new(false),
        }
    }

    pub(super) fn admit_yield(&self) -> Option<RuntimeEvent> {
        // Repeated requests while the actor has not observed the first one have
        // the same effect. Keep synchronous JavaScript loops from flooding IPC.
        (!self.yield_pending.swap(true, Ordering::AcqRel)).then_some(RuntimeEvent::YieldRequested)
    }

    pub(crate) fn release_yield(&self) {
        self.yield_pending.store(false, Ordering::Release);
    }

    fn admit(&self, mut item: FunctionCallOutputContentItem) -> Option<RuntimeEvent> {
        loop {
            let admitted_bytes = output_item_bytes(&item);
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(next) = state
                .admitted_bytes
                .checked_add(admitted_bytes)
                .filter(|next| *next <= self.max_bytes)
            {
                state.admitted_bytes = next;
                return Some(RuntimeEvent::ContentItem {
                    leading_item: None,
                    item,
                    admitted_bytes,
                });
            }

            match item {
                FunctionCallOutputContentItem::AttributedText { text, attribution } => {
                    // Attribution is optional. Recheck plain text before reporting loss,
                    // without holding the admission lock while encoding it.
                    drop(state);
                    drop(attribution);
                    item = FunctionCallOutputContentItem::InputText { text };
                }
                _ => return Self::record_loss(&mut state, output_payload_bytes(&item)),
            }
        }
    }

    fn admit_crop(
        &self,
        notice: FunctionCallOutputContentItem,
        image: FunctionCallOutputContentItem,
    ) -> Option<RuntimeEvent> {
        let notice_bytes = output_item_bytes(&notice);
        let image_bytes = output_item_bytes(&image);
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(next) = state
            .admitted_bytes
            .checked_add(notice_bytes)
            .and_then(|used| used.checked_add(image_bytes))
            .filter(|next| *next <= self.max_bytes)
        else {
            let overflow = Self::record_loss(&mut state, output_payload_bytes(&notice));
            let image_overflow = Self::record_loss(&mut state, output_payload_bytes(&image));
            return overflow.or(image_overflow);
        };
        state.admitted_bytes = next;
        // Keep the pair together across time-based observations and yields.
        Some(RuntimeEvent::ContentItem {
            leading_item: Some(notice),
            item: image,
            admitted_bytes: notice_bytes + image_bytes,
        })
    }

    fn record_loss(state: &mut OutputAdmissionState, bytes: usize) -> Option<RuntimeEvent> {
        state.output_loss.discarded_items = state.output_loss.discarded_items.saturating_add(1);
        state.output_loss.discarded_bytes_lower_bound = state
            .output_loss
            .discarded_bytes_lower_bound
            .saturating_add(bytes as u64);
        if !state.overflow_reported {
            state.overflow_reported = true;
            return Some(RuntimeEvent::ContentItem {
                leading_item: None,
                item: FunctionCallOutputContentItem::InputText {
                    text: OUTPUT_LIMIT_MESSAGE.to_string(),
                },
                admitted_bytes: 0,
            });
        }
        None
    }

    /// Rejects text whose raw bytes alone cannot fit, before copying it out of
    /// V8. Admission still charges the full encoded size after conversion.
    pub(super) fn reject_before_conversion(&self, bytes: usize) -> Option<Option<RuntimeEvent>> {
        self.reject_before_conversion_with_overhead(bytes, TEXT_ITEM_ENCODING_OVERHEAD)
    }

    pub(super) fn reject_before_conversion_with_overhead(
        &self,
        bytes: usize,
        overhead: usize,
    ) -> Option<Option<RuntimeEvent>> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let required = bytes.saturating_add(overhead);
        if required <= self.max_bytes.saturating_sub(state.admitted_bytes) {
            return None;
        }
        Some(Self::record_loss(&mut state, bytes))
    }

    pub(super) fn output_loss(&self) -> Option<codex_code_mode_protocol::OutputLoss> {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (state.output_loss.discarded_items > 0).then(|| state.output_loss.clone())
    }

    pub(crate) fn release(&self, released_bytes: usize) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        debug_assert!(state.admitted_bytes >= released_bytes);
        state.admitted_bytes = state.admitted_bytes.saturating_sub(released_bytes);
        if state.admitted_bytes == 0 {
            state.overflow_reported = false;
        }
    }
}

/// Bytes an item occupies in a serialized response's content array: its JSON
/// encoding, which matches the host wire item, plus a separator. Escaping is
/// charged, so admitted output fits a frame however much of it is escaped.
fn output_item_bytes(item: &FunctionCallOutputContentItem) -> usize {
    let mut counter = JsonByteCounter::default();
    match serde_json::to_writer(&mut counter, item) {
        Ok(()) => counter.bytes.saturating_add(1),
        Err(_) => usize::MAX,
    }
}

/// Raw payload bytes, a lower bound on what discarding an item loses.
fn output_payload_bytes(item: &FunctionCallOutputContentItem) -> usize {
    match item {
        FunctionCallOutputContentItem::InputText { text }
        | FunctionCallOutputContentItem::AttributedText { text, .. } => text.len(),
        FunctionCallOutputContentItem::InputImage { image_url, .. } => image_url.len(),
    }
}

impl RuntimeState {
    pub(super) fn emit_output(&self, item: FunctionCallOutputContentItem) {
        self.try_emit_output(item);
    }

    pub(super) fn emit_crop(
        &self,
        notice: FunctionCallOutputContentItem,
        image: FunctionCallOutputContentItem,
    ) {
        if !self.exit_requested
            && let Some(event) = self.output_admission.admit_crop(notice, image)
        {
            let _ = self.event_tx.send(event);
        }
    }

    pub(super) fn try_emit_output(&self, item: FunctionCallOutputContentItem) -> bool {
        !self.exit_requested
            && self
                .output_admission
                .admit(item)
                .is_some_and(|event| {
                    // A zero-charge content event announces overflow; it
                    // does not carry the submitted item.
                    let admitted = matches!(
                        &event,
                        RuntimeEvent::ContentItem { admitted_bytes, .. } if *admitted_bytes != 0
                    );
                    self.event_tx.send(event).is_ok() && admitted
                })
    }
}
