//! Bounds expanded telemetry before it reaches the single ordered sender.

use crate::accepted_lines::accepted_line_repo_hash_for_cwd;
use crate::events::TrackEventRequest;
use crate::skill_identity::skill_id_for_local_skill;
use codex_git_utils::collect_git_info;
use codex_git_utils::get_git_repo_root;
use std::collections::HashMap;
use std::io;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Semaphore;
use tokio::time::Instant;

pub(crate) const MAX_BATCH_EVENTS: usize = 32;
pub(crate) const MAX_BATCH_BYTES: usize = 256 * 1024;
pub(crate) const DISPATCH_QUEUE_BATCHES: usize = 8;
const MAX_REDUCTION_EVENTS: usize = MAX_BATCH_EVENTS * DISPATCH_QUEUE_BATCHES;
const MAX_REDUCTION_BYTES: usize = MAX_BATCH_BYTES * DISPATCH_QUEUE_BATCHES;
const ENRICHMENT_BUDGET: Duration = Duration::from_secs(1);
const PREFIX: &[u8] = b"{\"events\":[";
const SUFFIX: &[u8] = b"]}";
// Reserve one separator per event in addition to object framing.
const MAX_EVENT_BYTES: usize = MAX_BATCH_BYTES - PREFIX.len() - SUFFIX.len() - 1;

#[derive(Default)]
pub(crate) struct DispatchEvents {
    pending: Vec<DispatchEvent>,
    bytes: usize,
    pub(crate) dropped: bool,
}

impl DispatchEvents {
    pub(crate) fn clear(&mut self) {
        *self = Self::default();
    }

    pub(crate) fn is_full(&self) -> bool {
        self.pending.len() == MAX_REDUCTION_EVENTS || self.bytes >= MAX_REDUCTION_BYTES
    }

    pub(crate) fn push(&mut self, event: TrackEventRequest) {
        self.push_with_repo(event, None);
    }

    pub(crate) fn push_with_repo(&mut self, event: TrackEventRequest, path: Option<PathBuf>) {
        if self.is_full() {
            self.dropped = true;
            return;
        }
        let isolated = event.should_send_in_isolated_request();
        let available = MAX_EVENT_BYTES.min(MAX_REDUCTION_BYTES - self.bytes - 1);
        let Some(json) = bounded_json(&event, available) else {
            self.dropped = true;
            return;
        };
        let charge = json.len() + 1;
        let (payload, charge) = if let Some(path) = path {
            let charge = charge.saturating_add(path.as_os_str().len());
            if charge > available {
                self.dropped = true;
                return;
            }
            (EventPayload::NeedsRepo { event: Box::new(event), path }, charge)
        } else {
            (EventPayload::Ready(json), charge)
        };
        self.bytes += charge;
        self.pending.push(DispatchEvent { payload, charge, isolated });
    }

    pub(crate) fn into_batches(self) -> impl Iterator<Item = Vec<DispatchEvent>> {
        let mut pending = self.pending.into_iter().peekable();
        std::iter::from_fn(move || {
            let first = pending.next()?;
            let mut bytes = first.charge + PREFIX.len() + SUFFIX.len();
            let isolated = first.isolated;
            let mut batch = vec![first];
            if !isolated {
                while batch.len() < MAX_BATCH_EVENTS
                    && pending.peek().is_some_and(|event| {
                        !event.isolated && bytes + event.charge <= MAX_BATCH_BYTES
                    })
                {
                    let Some(event) = pending.next() else { break };
                    bytes += event.charge;
                    batch.push(event);
                }
            }
            Some(batch)
        })
    }
}

pub(crate) struct DispatchEvent {
    payload: EventPayload,
    charge: usize,
    isolated: bool,
}

enum EventPayload {
    Ready(Vec<u8>),
    NeedsRepo { event: Box<TrackEventRequest>, path: PathBuf },
}

struct BoundedJson {
    bytes: Vec<u8>,
    limit: usize,
}

impl Write for BoundedJson {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.len() > self.limit - self.bytes.len() {
            return Err(io::Error::other("analytics event exceeds byte budget"));
        }
        self.bytes.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn bounded_json(event: &TrackEventRequest, limit: usize) -> Option<Vec<u8>> {
    let mut sink = BoundedJson { bytes: Vec::new(), limit };
    serde_json::to_writer(&mut sink, event).ok()?;
    Some(sink.bytes)
}

pub(crate) struct RepositoryEnricher {
    // A lookup that outlives the send budget remains owned by this permit
    // until it finishes; the sender does not pile up detached filesystem work.
    available: Arc<Semaphore>,
}

impl Default for RepositoryEnricher {
    fn default() -> Self {
        Self { available: Arc::new(Semaphore::new(1)) }
    }
}

impl RepositoryEnricher {
    pub(crate) async fn prepare(&self, events: Vec<DispatchEvent>) -> (Option<Vec<u8>>, bool) {
        let deadline = Instant::now() + ENRICHMENT_BUDGET;
        let mut repos = HashMap::new();
        let mut payload = PREFIX.to_vec();
        let mut dropped = false;
        for event in events {
            let json = match event.payload {
                EventPayload::Ready(json) => Some(json),
                EventPayload::NeedsRepo { event, path } => {
                    let (event, updated_repos) = self.enrich(*event, path, repos, deadline).await;
                    repos = updated_repos;
                    event.as_ref().and_then(|event| bounded_json(event, MAX_EVENT_BYTES))
                }
            };
            let Some(json) = json else {
                dropped = true;
                continue;
            };
            let separator = usize::from(payload.len() != PREFIX.len());
            if payload.len() + separator + json.len() + SUFFIX.len() > MAX_BATCH_BYTES {
                dropped = true;
                continue;
            }
            if separator != 0 {
                payload.push(b',');
            }
            payload.extend_from_slice(&json);
        }
        if payload.len() == PREFIX.len() {
            return (None, dropped);
        }
        payload.extend_from_slice(SUFFIX);
        (Some(payload), dropped)
    }

    async fn enrich(
        &self,
        event: TrackEventRequest,
        path: PathBuf,
        repos: HashMap<PathBuf, Option<String>>,
        deadline: Instant,
    ) -> (Option<TrackEventRequest>, HashMap<PathBuf, Option<String>>) {
        let accepted_line = matches!(event, TrackEventRequest::AcceptedLineFingerprints(_));
        let permit = if Instant::now() < deadline {
            Arc::clone(&self.available).try_acquire_owned().ok()
        } else {
            None
        };
        let Some(permit) = permit else {
            return (accepted_line.then_some(event), repos);
        };
        // Keep the un-enriched accepted-line event for a lookup timeout. A
        // skill has no useful identity until its repository context is known.
        if let TrackEventRequest::AcceptedLineFingerprints(mut event) = event {
            let lookup = tokio::spawn(async move {
                let _permit = permit;
                accepted_line_repo_hash_for_cwd(&path).await
            });
            event.event_params.repo_hash = tokio::time::timeout_at(deadline, lookup)
                .await.ok().and_then(Result::ok).flatten();
            return (Some(TrackEventRequest::AcceptedLineFingerprints(event)), repos);
        }
        let TrackEventRequest::SkillInvocation(mut event) = event else {
            return (Some(event), repos);
        };
        let lookup = tokio::spawn(async move {
            let _permit = permit;
            let (path, root) = tokio::task::spawn_blocking(move || {
                let root = get_git_repo_root(&path);
                (path, root)
            }).await.ok()?;
            let mut repos = repos;
            let repo_url = if let Some(root) = root.as_ref() {
                if let Some(url) = repos.get(root) {
                    url.clone()
                } else {
                    let url = collect_git_info(root).await.and_then(|info| info.repository_url);
                    repos.insert(root.clone(), url.clone());
                    url
                }
            } else {
                None
            };
            event = tokio::task::spawn_blocking(move || {
                event.skill_id = skill_id_for_local_skill(
                    repo_url.as_deref(), root.as_deref(), &path, &event.skill_name,
                );
                event.event_params.repo_url = repo_url;
                event
            }).await.ok()?;
            Some((TrackEventRequest::SkillInvocation(event), repos))
        });
        match tokio::time::timeout_at(deadline, lookup).await {
            Ok(Ok(Some((event, repos)))) => (Some(event), repos),
            _ => (None, HashMap::new()),
        }
    }
}
