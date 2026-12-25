use std::io;
use std::path::Path;
use std::time::Duration;
use std::time::Instant;

use super::KIND;
use super::MAX_PAYLOAD_BYTES;
use super::digest;
use super::enroll_payload_path_for_sync;
use super::may_be_reference;
use super::objects;
use super::plain_replay;
use super::read_object;
use super::replay_chunks;
use super::replay_wire_splice;
use super::root;

/// Per-append aggregate only; blocking hydrators return their local contribution.
#[derive(Default)]
pub(crate) struct AppendPayloadTiming {
    pub(crate) candidates: usize,
    pub(crate) bytes_read: u64,
    pub(crate) read: Duration,
    pub(crate) sha256: Duration,
    pub(crate) parse: Duration,
    pub(crate) plain_replay_projected: usize,
    /// Current-format replay references enrolled after a presence/size check only.
    pub(crate) replay_size_checked: usize,
    pub(crate) enroll: Duration,
    pub(crate) envelope: Duration,
}

impl AppendPayloadTiming {
    pub(crate) fn add(&mut self, other: Self) {
        self.candidates += other.candidates;
        self.bytes_read += other.bytes_read;
        self.read += other.read;
        self.sha256 += other.sha256;
        self.parse += other.parse;
        self.plain_replay_projected += other.plain_replay_projected;
        self.replay_size_checked += other.replay_size_checked;
        self.enroll += other.enroll;
        self.envelope += other.envelope;
    }
}

pub(crate) fn time_append_stage<T>(elapsed: Option<&mut Duration>, run: impl FnOnce() -> T) -> T {
    if let Some(elapsed) = elapsed {
        let start = Instant::now();
        let result = run();
        *elapsed += start.elapsed();
        result
    } else {
        run()
    }
}

fn read_payload(
    directory: &Path,
    sha256: &str,
    bytes: u64,
    mut timing: Option<&mut AppendPayloadTiming>,
) -> io::Result<Vec<u8>> {
    if sha256.len() != 64
        || !sha256.bytes().all(|byte| byte.is_ascii_hexdigit())
        || bytes > MAX_PAYLOAD_BYTES
    {
        return Err(io::Error::other("invalid rollout payload reference"));
    }
    let payload = time_append_stage(timing.as_mut().map(|t| &mut t.read), || {
        read_payload_bytes(directory, sha256, bytes)
    })?;
    if let Some(timing) = timing.as_mut() {
        timing.bytes_read += payload.len() as u64;
    }
    if payload.len() as u64 != bytes
        || time_append_stage(timing.map(|t| &mut t.sha256), || digest(&payload)) != sha256
    {
        return Err(io::Error::other("rollout payload checksum mismatch"));
    }
    Ok(payload)
}

fn read_payload_bytes(directory: &Path, sha256: &str, bytes: u64) -> io::Result<Vec<u8>> {
    let path = directory.join(format!("{sha256}.json"));
    read_object(&path, bytes)
}

pub(crate) fn hydrate_line(path: &Path, line: String) -> io::Result<String> {
    hydrate_line_with_limit(path, line, false, u64::MAX)
}

pub(crate) enum HydratedRecord {
    Text(String),
    Parsed(serde_json::Value),
}

pub(crate) fn hydrate_record(
    path: &Path,
    line: String,
    enroll: bool,
    decode_value: bool,
    timing: Option<&mut AppendPayloadTiming>,
) -> io::Result<HydratedRecord> {
    hydrate_record_with_limit(path, line, enroll, decode_value, u64::MAX, timing)
}

fn hydrate_line_with_limit(
    path: &Path,
    line: String,
    enroll: bool,
    max_bytes: u64,
) -> io::Result<String> {
    match hydrate_record_with_limit(path, line, enroll, false, max_bytes, None)? {
        HydratedRecord::Text(line) => Ok(line),
        HydratedRecord::Parsed(_) => unreachable!("text-only hydration"),
    }
}

pub(super) struct AuthenticatedPayload {
    pub(super) payload: Vec<u8>,
    objects: Vec<(std::path::PathBuf, u64)>,
}

pub(super) fn read_authenticated_payload(
    path: &Path,
    reference: &serde_json::Value,
    max_bytes: u64,
    mut timing: Option<&mut AppendPayloadTiming>,
) -> io::Result<AuthenticatedPayload> {
    let sha256 = reference["payload"]["sha256"]
        .as_str()
        .ok_or_else(|| io::Error::other("rollout payload has no hash"))?;
    let bytes = reference["payload"]["bytes"]
        .as_u64()
        .ok_or_else(|| io::Error::other("rollout payload has no byte length"))?;
    if bytes > max_bytes {
        return Err(io::Error::other(format!(
            "rollout payload exceeds the {max_bytes}-byte limit"
        )));
    }
    let directory = root(path);
    let objects = objects(&directory, &reference["payload"])?;
    if max_bytes < u64::MAX && objects.iter().map(|(_, size)| size).sum::<u64>() > max_bytes {
        return Err(io::Error::other(
            "stored rollout payload exceeds byte limit",
        ));
    }
    let payload = if objects[0]
        .0
        .extension()
        .is_some_and(|e| e == replay_chunks::SUFFIX)
    {
        let blocks = replay_chunks::manifest(&reference["payload"])?
            .ok_or_else(|| io::Error::other("missing chunk representation"))?;
        let data = time_append_stage(timing.as_deref_mut().map(|t| &mut t.read), || {
            replay_chunks::read(&directory, &blocks, bytes)
        })?;
        if let Some(t) = timing.as_deref_mut() {
            t.bytes_read += data.len() as u64;
        }
        if time_append_stage(timing.as_deref_mut().map(|t| &mut t.sha256), || {
            digest(&data)
        }) != sha256
        {
            return Err(io::Error::other("rollout payload checksum mismatch"));
        }
        data
    } else {
        read_payload(&directory, sha256, bytes, timing)?
    };
    Ok(AuthenticatedPayload { payload, objects })
}

fn hydrate_record_with_limit(
    path: &Path,
    line: String,
    enroll: bool,
    decode_value: bool,
    max_bytes: u64,
    mut timing: Option<&mut AppendPayloadTiming>,
) -> io::Result<HydratedRecord> {
    if !may_be_reference(&line) {
        return Ok(HydratedRecord::Text(line));
    }
    if let Some(timing) = timing.as_mut() {
        timing.candidates += 1;
    }
    let mut reference: serde_json::Value = match time_append_stage(
        timing.as_mut().map(|t| &mut t.parse),
        || serde_json::from_str(&line),
    ) {
        Ok(value) => value,
        Err(_) => return Ok(HydratedRecord::Text(line)), // Preserve torn-line handling.
    };
    if reference["type"] != KIND {
        return Ok(HydratedRecord::Text(line));
    }
    let AuthenticatedPayload { payload, objects } =
        read_authenticated_payload(path, &reference, max_bytes, timing.as_deref_mut())?;
    // Keep large nested bodies as borrowed JSON. Materializing a diagnostic
    // snapshot here only to serialize it for the canonical decoder duplicates
    // its entire object tree on every history read and cold resume.
    if !enroll && reference["payload"]["item_type"] == "context_replay"
        && payload.windows(replay_wire_splice::KEY.len()).any(|window| window == replay_wire_splice::KEY.as_bytes())
    {
        let mut item: serde_json::Value = serde_json::from_slice(&payload)?;
        if item.pointer("/payload/capture/transport_request_splice_v1").is_some() {
            check_payload_type(&item["type"], &reference["payload"]["item_type"])?;
            replay_wire_splice::expand(&mut item, max_bytes)?;
            item["timestamp"] = reference["timestamp"].take();
            item["format_version"] = reference["format_version"].take();
            if decode_value {
                return Ok(HydratedRecord::Parsed(item));
            }
            let line = serde_json::to_string(&item)?;
            if line.len() as u64 > max_bytes {
                return Err(io::Error::other(format!(
                    "hydrated rollout payload exceeds the remaining {max_bytes}-byte export budget"
                )));
            }
            return Ok(HydratedRecord::Text(line));
        }
    }
    let mut projected_plain_replay = false;
    let append_value = decode_value.then(|| {
        time_append_stage(timing.as_mut().map(|t| &mut t.parse), || {
            if enroll
                && reference["payload"]["item_type"].as_str() == Some("context_replay")
                && let Some(projected) = plain_replay::try_project(&line, &payload)
            {
                projected_plain_replay = true;
                return Ok(projected);
            }
            serde_json::from_slice(&payload)
        })
    });
    if let Some(timing) = timing.as_mut() {
        timing.plain_replay_projected += usize::from(projected_plain_replay);
    }
    if let Some(Ok(serde_json::Value::Object(mut item))) = append_value
        && item.len() == 2
        && item.contains_key("payload")
        && item.contains_key("type")
    {
        let item_type = item.get("type").unwrap_or(&serde_json::Value::Null);
        check_payload_type(item_type, &reference["payload"]["item_type"])?;
        if enroll {
            time_append_stage(timing.as_mut().map(|t| &mut t.enroll), || {
                for (object, _) in &objects {
                    enroll_payload_path_for_sync(path, object.clone());
                }
            });
        }
        // Same precedence as text hydration: record metadata belongs to
        // the reference, which can share one body across multiple records.
        return time_append_stage(timing.map(|t| &mut t.envelope), || {
            item.insert("timestamp".to_owned(), reference["timestamp"].take());
            item.insert("format_version".to_owned(), reference["format_version"].take());
            Ok(HydratedRecord::Parsed(serde_json::Value::Object(item)))
        });
    }
    // For noncanonical bodies keep text hydration's normalization and error
    // classification (including serde_json's reserved first-key handling).
    let (item, item_type) =
        time_append_stage(timing.as_mut().map(|t| &mut t.parse), || {
            let item: std::collections::BTreeMap<String, &serde_json::value::RawValue> =
                serde_json::from_slice(&payload)?;
            let item_type: serde_json::Value = item
                .get("type")
                .map(|value| serde_json::from_str(value.get()))
                .transpose()?
                .unwrap_or(serde_json::Value::Null);
            Ok::<_, io::Error>((item, item_type))
        })?;
    check_payload_type(&item_type, &reference["payload"]["item_type"])?;
    if enroll {
        time_append_stage(timing.as_mut().map(|t| &mut t.enroll), || {
            for (object, _) in &objects {
                enroll_payload_path_for_sync(path, object.clone());
            }
        });
    }
    time_append_stage(timing.map(|t| &mut t.envelope), move || {
        let mut item = item;
        let timestamp = serde_json::value::to_raw_value(&reference["timestamp"])?;
        let format_version = serde_json::value::to_raw_value(&reference["format_version"])?;
        item.insert("timestamp".to_owned(), &timestamp);
        item.insert("format_version".to_owned(), &format_version);
        serde_json::to_string(&item)
            .map(HydratedRecord::Text)
            .map_err(io::Error::other)
    })
}

fn check_payload_type(
    item_type: &serde_json::Value,
    expected: &serde_json::Value,
) -> io::Result<()> {
    if item_type != expected || item_type == KIND {
        return Err(io::Error::other("rollout payload type mismatch"));
    }
    Ok(())
}
