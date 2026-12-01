//! Bounded journal pressure benchmark: inert numeric metadata, no app or models.
//! Arm runtime observations and supply a fresh absolute output directory.
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::time::Instant;

use codex_protocol::timing::{observations, process_clock_domain_id};
use serde_json::{Value, json};

const ROLLOVER: &str = "CODEX_RUNTIME_OBSERVATIONS_ROLLOVER";
const MAX_NOTICE_BYTES: usize = 1024;

type Failure = Box<dyn std::error::Error>;

fn main() -> Result<ExitCode, Failure> {
    if std::env::var(ROLLOVER).as_deref() != Ok("0") {
        // Select the intended capacity before the journal initializes, without
        // changing the parent environment or the production rollover default.
        let status = Command::new(std::env::current_exe()?)
            .args(std::env::args_os().skip(1))
            .env(ROLLOVER, "0")
            .status()?;
        return Ok(if status.success() { ExitCode::SUCCESS } else { ExitCode::FAILURE });
    }
    run()?;
    Ok(ExitCode::SUCCESS)
}

fn journal_path(directory: &Path, suffix: &str) -> PathBuf {
    directory.join(format!(
        "runtime-{}-{}{suffix}.jsonl",
        std::process::id(),
        process_clock_domain_id()
    ))
}

#[derive(Default)]
struct Pressure {
    accepted: usize,
    last: Option<observations::Receipt>,
    stopped: bool,
}

impl Pressure {
    fn record(
        &mut self,
        kind: &str,
        operation: &str,
        data: Value,
    ) -> bool {
        if let Some(receipt) = observations::record(kind, "", "", operation, data) {
            self.accepted += 1;
            self.last = Some(receipt);
            true
        } else {
            self.stopped = true;
            false
        }
    }

    fn require_exhausted(
        &self, directory: &Path, lane: &str, suffix: &str, preexisting_rows: usize,
    ) -> Result<(), Failure> {
        let last = self.last.as_ref().ok_or_else(|| format!("{lane}: no retained pressure row"))?;
        if !self.stopped {
            return Err(format!("{lane}: workload ended before the lane stopped").into());
        }
        // Only the bounded final notice is needed. Check its actual byte
        // boundary and its exact retained predecessor, not just record(None).
        let mut file = File::open(journal_path(directory, suffix))?;
        let end = file.seek(SeekFrom::End(0))?;
        let begin = end.saturating_sub(MAX_NOTICE_BYTES as u64 + 1);
        file.seek(SeekFrom::Start(begin))?;
        let mut tail = Vec::new();
        file.take(end - begin).read_to_end(&mut tail)?;
        let line = tail
            .strip_suffix(b"\n")
            .ok_or_else(|| format!("{lane}: missing complete terminal journal row"))?;
        let start = line.iter().rposition(|&byte| byte == b'\n')
            .map(|position| position + 1)
            .or((begin == 0).then_some(0))
            .ok_or_else(|| format!("{lane}: missing bounded exhaustion notice"))?;
        let notice: Value = serde_json::from_slice(&line[start..])?;
        let data = &notice["data"];
        if notice["kind"] != "capture_overflow"
            || notice["journal_lane"] != lane
            || notice["lane_seq"].as_u64() != Some((self.accepted + preexisting_rows) as u64 + 1)
            || data["reason"] != "byte_limit"
            || data["retained_bytes"].as_u64() != Some(begin + start as u64)
            || data["last_retained_event_id"].as_str() != Some(last.id.as_str())
        {
            return Err(format!("{lane}: invalid or absent byte-limit notice (kind={:?}, reason={:?})",
                notice.get("kind"), data.get("reason")).into());
        }
        Ok(())
    }
}

fn run() -> Result<(), Failure> {
    let started = Instant::now();
    let small = std::env::args().any(|arg| arg == "--small-rows");
    let stress_mobile = std::env::args().any(|arg| arg == "--stress-mobile");
    let stress_lifecycle = std::env::args().any(|arg| arg == "--stress-lifecycle");
    let late_rpc = std::env::args().any(|arg| arg == "--late-rpc");
    let block_secondary = std::env::args().any(|arg| arg == "--block-secondary");

    if std::env::var("CODEX_RUNTIME_OBSERVATIONS").as_deref() != Ok("1") {
        return Err("benchmark requires CODEX_RUNTIME_OBSERVATIONS=1".into());
    }
    let directory = PathBuf::from(std::env::var_os("CODEX_RUNTIME_OBSERVATIONS_DIR")
        .ok_or("benchmark requires CODEX_RUNTIME_OBSERVATIONS_DIR")?);
    if !directory.is_absolute() || !directory.is_dir() {
        return Err("benchmark requires an existing absolute output directory".into());
    }
    if block_secondary {
        for suffix in ["-mobile", "-lifecycle"] {
            OpenOptions::new().write(true).create_new(true)
                .open(journal_path(&directory, suffix))?;
        }
    }
    let (requested, selected, lanes) = observations::startup_status();
    let expected_lanes: &[_] = if block_secondary {
        &["runtime", "request"]
    } else {
        &["runtime", "mobile", "lifecycle", "request"]
    };
    if !requested || selected.as_deref() != Some(directory.as_path()) || lanes.as_slice() != expected_lanes {
        return Err(format!("benchmark could not initialize expected recording lanes: {lanes:?}").into());
    }

    let ids = if small { 0 } else { 65536 };
    let batch_limit = if small { 300000 } else { 300 };
    let metadata = json!({"counter_ids": vec![0_u32; ids]});
    let mut ordinary = Pressure::default();
    for index in 0..batch_limit {
        if !ordinary.record("journal_pressure", &format!("batch-{index}"), metadata.clone()) {
            break;
        }
    }
    let ordinary_after_cap = observations::record("journal_pressure", "", "", "after-cap", json!({}));
    let mobile_after_cap = observations::record("mobile_rpc_received", "", "", "pressure-request",
        json!({"schema_version":1,"connection_id":1,"method":"thread/resume"}));
    let mut mobile = Pressure::default();
    if stress_mobile {
        for index in 0..batch_limit {
            if !mobile.record("mobile_pressure", &format!("batch-{index}"), metadata.clone()) {
                break;
            }
        }
    }
    let late_ingress = late_rpc.then(|| {
        let operation = "late-pressure-request";
        let ingress = observations::record("mobile_rpc_received", "", "", operation,
            json!({"schema_version":1,"connection_id":1,"method":"thread/resume"}));
        observations::Span::start("mobile_rpc_response", "", "", operation, json!({}))
            .finish("owner_returned_not_peer_receipt", json!({}));
        ingress.is_some()
    });
    let retirement_after_cap = observations::record("mobile_connection_retired", "", "", "connection-1",
        json!({"schema_version":1,"connection_id":1,"reason":"peer_closed"}));
    let mut retirements = Pressure::default();
    if stress_lifecycle {
        for index in 0..1000 {
            if !retirements.record("mobile_connection_retired", &format!("connection-{index}"),
                json!({"schema_version":1,"connection_id":index,"reason":"peer_closed"})) {
                break;
            }
        }
    }
    let wall_seconds = started.elapsed().as_secs_f64();
    ordinary.require_exhausted(&directory, "runtime", "", 0)?;
    if !block_secondary {
        if stress_mobile {
            mobile.require_exhausted(&directory, "mobile", "-mobile", 0)?;
        }
        if stress_lifecycle {
            // The post-cap retirement probe is itself the first lifecycle row.
            retirements.require_exhausted(&directory, "lifecycle", "-lifecycle", 1)?;
        }
    }
    if ordinary_after_cap.is_some() || mobile_after_cap.is_none() || late_ingress == Some(false)
        || retirement_after_cap.is_some() == block_secondary
        || (block_secondary && (mobile.accepted != 0 || retirements.accepted != 0))
    {
        return Err("benchmark pressure probes did not observe the expected lane isolation".into());
    }
    if let Some(ingress_received) = late_ingress {
        let workload = if block_secondary {
            "late-rpc-after-detail-lane-unavailable"
        } else if stress_mobile {
            "late-rpc-after-detail-pressure"
        } else {
            "late-rpc-after-runtime-pressure"
        };
        println!("{}", json!({"workload":workload, "ingress_received":ingress_received}));
    }
    println!("{}", json!({"workload":"native-journal-pressure-v1", "batch_limit":batch_limit,
        "stress_lifecycle":stress_lifecycle,"retirements_accepted":retirements.accepted,"block_secondary":block_secondary,
        "numeric_ids_per_batch":ids, "stress_mobile":stress_mobile, "mobile_batches_accepted":mobile.accepted,
        "ordinary_batches_accepted":ordinary.accepted,
        "ordinary_after_cap":ordinary_after_cap.is_some(), "mobile_after_cap":mobile_after_cap.is_some(),
        "retirement_after_cap":retirement_after_cap.is_some(), "wall_seconds":wall_seconds}));
    Ok(())
}
