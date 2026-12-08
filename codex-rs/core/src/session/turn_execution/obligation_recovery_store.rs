//! Thread-local, model-invisible custody for obligation recovery checkpoints.

use std::future::ready;
use std::io;
use std::io::Write;

use codex_protocol::ThreadId;
use codex_protocol::protocol::RolloutItem;
use codex_protocol::protocol::SessionDiagnosticsItem;
use codex_rollout::RolloutRecorder;
use codex_thread_store::InMemoryThreadStore;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;
use sha2::Digest;
use sha2::Sha256;
use tokio::sync::Mutex;
use uuid::Uuid;

use crate::session::Session;

// This key identifies the record family even when a reader cannot decode a
// newer schema. The policy-specific schema belongs to the state producer.
const RECORD_KEY: &str = "obligation_recovery_checkpoint";
const SCHEMA_VERSION: u8 = 1;
const MAX_STATE_BYTES: usize = 512 * 1024;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Checkpoint<T> {
    version: u8,
    sha256: String,
    state: T,
}

#[derive(Default)]
enum Cache {
    #[default]
    Unloaded,
    Loaded(Option<Value>),
    // Set before the first append await. An interrupted append or failed
    // barrier may already have reached the owner: flush and reread before
    // using the old state or deciding whether a retry needs another append.
    NeedsBarrier,
}

pub(super) async fn load(session: &Session) -> io::Result<Option<Value>> {
    let store = session
        .session_extension_data()
        .get_or_init(Mutex::<Cache>::default);
    let mut cache = store.lock().await;
    Ok(load_locked(session, &mut cache).await?.clone())
}

pub(super) async fn save(session: &Session, state: &Value) -> io::Result<()> {
    let sha256 = state_digest(state, io::ErrorKind::InvalidInput)?;
    let store = session
        .session_extension_data()
        .get_or_init(Mutex::<Cache>::default);
    let mut cache = store.lock().await;
    if load_locked(session, &mut cache).await?.as_ref() == Some(state) {
        return Ok(());
    }
    if session.live_thread().is_some() {
        let mut observation = serde_json::Map::new();
        observation.insert(
            RECORD_KEY.into(),
            serde_json::to_value(Checkpoint {
                version: SCHEMA_VERSION,
                sha256,
                state,
            })
            .map_err(io::Error::other)?,
        );
        let row = RolloutItem::SessionDiagnostics(SessionDiagnosticsItem {
            schema_version: SCHEMA_VERSION,
            thread_id: session.thread_id,
            startup_id: Uuid::new_v4(),
            first_observation_index: 0,
            observations: vec![Value::Object(observation)],
            runtime_journal: None,
        });
        *cache = Cache::NeedsBarrier;
        session.persist_rollout_items_then_sync(&[row]).await?;
    }
    // The only writerless success is an explicitly ephemeral Session. In that
    // case load_locked already established that there is no rollout to write.
    *cache = Cache::Loaded(Some(state.clone()));
    Ok(())
}

async fn load_locked<'a>(session: &Session, cache: &'a mut Cache) -> io::Result<&'a Option<Value>> {
    if !matches!(cache, Cache::Loaded(_)) {
        let state = match session.live_thread() {
            Some(thread) => {
                if matches!(cache, Cache::NeedsBarrier) {
                    thread.flush_durable().await.map_err(io::Error::other)?;
                } else {
                    // Materialize a lazily created rollout and settle the
                    // existing writer before treating absence as an old thread.
                    thread.persist().await.map_err(io::Error::other)?;
                }
                let mut latest = None;
                if let Some(path) = thread.local_rollout_path().await.map_err(io::Error::other)? {
                    // Use the native reader for both rollout representations;
                    // it streams decoded rows and reports unreadable gaps.
                    let (thread_id, skipped) =
                        RolloutRecorder::try_for_each_rollout_item(&path, |row| {
                            observe(&mut latest, session.thread_id, row);
                            ready(Ok(()))
                        })
                        .await?;
                    if thread_id != Some(session.thread_id) {
                        return Err(invalid_checkpoint("the rollout identity did not match"));
                    }
                    if skipped != 0 {
                        return Err(invalid_checkpoint(
                            "the rollout has unreadable records; the latest checkpoint cannot be established",
                        ));
                    }
                } else if session
                    .services
                    .thread_store
                    .as_any()
                    .is::<InMemoryThreadStore>()
                {
                    // This explicit process-local backend can reconnect in
                    // the same process but cannot retain state across restart.
                    let history = thread.load_history(true).await.map_err(io::Error::other)?;
                    if history.thread_id != session.thread_id {
                        return Err(invalid_checkpoint(
                            "the in-memory rollout identity did not match",
                        ));
                    }
                    for row in history.items {
                        observe(&mut latest, session.thread_id, row);
                    }
                } else {
                    return Err(io::Error::other(
                        "obligation recovery cannot verify history completeness for this rollout backend",
                    ));
                }
                latest.map(decode).transpose()?
            }
            None if session.thread_config_snapshot().await.ephemeral => None,
            None => {
                return Err(io::Error::other(
                    "obligation recovery rollout writer is unavailable",
                ));
            }
        };
        *cache = Cache::Loaded(state);
    }
    let Cache::Loaded(state) = cache else {
        unreachable!("load either initializes the cache or returns an error")
    };
    Ok(state)
}

fn observe(latest: &mut Option<(u8, Value)>, thread_id: ThreadId, row: RolloutItem) {
    let RolloutItem::SessionDiagnostics(row) = row else {
        return;
    };
    // Inherited fork history carries the source thread ID. It must not seed
    // the fork's recovery budget or displace a checkpoint of this thread.
    if row.thread_id == thread_id {
        for mut observation in row.observations {
            if let Some(record) = observation
                .as_object_mut()
                .and_then(|object| object.remove(RECORD_KEY))
            {
                *latest = Some((row.schema_version, record));
            }
        }
    }
}

fn decode((row_version, record): (u8, Value)) -> io::Result<Value> {
    let checkpoint: Checkpoint<Value> = serde_json::from_value(record)
        .map_err(|_| invalid_checkpoint("the latest checkpoint has an invalid envelope"))?;
    if row_version != SCHEMA_VERSION || checkpoint.version != SCHEMA_VERSION {
        return Err(invalid_checkpoint(
            "the latest checkpoint uses an unsupported schema",
        ));
    }
    if state_digest(&checkpoint.state, io::ErrorKind::InvalidData)? != checkpoint.sha256 {
        return Err(invalid_checkpoint("the latest checkpoint failed its state digest"));
    }
    Ok(checkpoint.state)
}

fn invalid_checkpoint(message: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("obligation recovery: {message}"),
    )
}

// Bound serialized state without building another potentially oversized copy.
fn state_digest(state: &Value, error_kind: io::ErrorKind) -> io::Result<String> {
    struct BoundedDigest {
        remaining: usize,
        hash: Sha256,
    }
    impl Write for BoundedDigest {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.remaining = self.remaining.checked_sub(bytes.len()).ok_or_else(|| {
                io::Error::other("obligation recovery checkpoint exceeds its size bound")
            })?;
            self.hash.update(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let mut digest = BoundedDigest {
        remaining: MAX_STATE_BYTES,
        hash: Sha256::new(),
    };
    serde_json::to_writer(&mut digest, state)
        .map_err(|error| io::Error::new(error_kind, error))?;
    Ok(hex::encode(digest.hash.finalize()))
}
