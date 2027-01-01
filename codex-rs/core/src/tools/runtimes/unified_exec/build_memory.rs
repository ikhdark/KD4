//! Decides how many jobs a Cargo build gets, from the memory that Windows has left.
//!
//! The builds of all sessions, and every other program, share that memory. When it runs out,
//! allocations fail in each of them, this process included. A build is never held back: it
//! starts at once, with fewer jobs.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;
use std::sync::Weak;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;

use codex_command_analysis::launch::CARGO_BUILD_JOBS;
use codex_command_analysis::launch::CargoBuild;
use codex_utils_pty::SystemMemory;

use crate::unified_exec::UnifiedExecProcess;

const MIB: u64 = 1024 * 1024;
// Measured over 208 builds for scripts/build/build-resources.toml. That pool governs only the
// builds that KD4's own scripts start; this covers the ones that a session starts directly.
const BUILD_BYTES: u64 = 2048 * MIB;
const JOB_BYTES: u64 = 256 * MIB;
const RESERVE_BYTES: u64 = 2048 * MIB;
/// Claims are estimates, and far too high for a small build. They alone never push another build
/// below this.
const FEWEST_JOBS: u64 = 4;
/// After this time a build has allocated nearly all that it will, so the system's numbers show it.
const RAMP: Duration = Duration::from_secs(180);

/// Memory that a started build has not allocated yet. Builds that start together would
/// otherwise all see the same free memory.
struct Claim {
    id: u64,
    since: Instant,
    bytes: u64,
    /// `None` until the launch has returned.
    process: Option<Weak<UnifiedExecProcess>>,
}

static CLAIMS: Mutex<Vec<Claim>> = Mutex::new(Vec::new());

fn claims() -> MutexGuard<'static, Vec<Claim>> {
    CLAIMS.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Gives the memory back if the build does not start.
pub(super) struct BuildClaim(Option<u64>);

impl BuildClaim {
    /// From here on the claim ends with the process.
    pub(super) fn follow(mut self, process: &Arc<UnifiedExecProcess>) {
        let id = self.0.take();
        if let Some(claim) = claims().iter_mut().find(|claim| Some(claim.id) == id) {
            claim.process = Some(Arc::downgrade(process));
        }
    }
}

impl Drop for BuildClaim {
    fn drop(&mut self) {
        if let Some(id) = self.0.take() {
            claims().retain(|claim| claim.id != id);
        }
    }
}

/// How many jobs fit besides the reserve and what other builds still claim.
fn fitting_jobs(memory: SystemMemory, claimed: u64) -> u64 {
    let free = memory.available_physical_bytes.min(memory.available_commit_bytes);
    free.saturating_sub(claimed.saturating_add(RESERVE_BYTES + BUILD_BYTES)) / JOB_BYTES
}

fn unallocated(claim: &Claim, now: Instant) -> u64 {
    let left = RAMP.saturating_sub(now.saturating_duration_since(claim.since));
    claim.bytes / RAMP.as_millis() as u64 * left.as_millis() as u64
}

/// Claims memory for the builds of a launch that is about to start. If the adjustable ones do not
/// fit, `env` limits them to what does.
pub(super) fn claim_build(build: CargoBuild, env: &mut HashMap<String, String>) -> BuildClaim {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let now = Instant::now();
    let mut claims = claims();
    claims.retain(|claim| {
        now.saturating_duration_since(claim.since) < RAMP
            && claim.process.as_ref().is_none_or(|process| {
                process.upgrade().is_some_and(|process| !process.has_exited())
            })
    });
    let claimed = claims.iter().fold(0u64, |sum, claim| sum.saturating_add(unallocated(claim, now)));
    let limit = SystemMemory::read()
        .zip(build.adjustable)
        .map(|(memory, jobs)| {
            let without_claims = fitting_jobs(memory, 0).clamp(1, FEWEST_JOBS);
            (fitting_jobs(memory, claimed).max(without_claims), jobs.fewest as u64)
        })
        .filter(|(fitting, fewest)| fitting < fewest)
        .map(|(fitting, _)| fitting);
    if let Some(jobs) = limit {
        env.insert(CARGO_BUILD_JOBS.to_owned(), jobs.to_string());
        tracing::info!(jobs, other_builds = claims.len(), "little memory is left for a Cargo build");
    }
    let jobs = limit
        .unwrap_or(build.adjustable.map_or(0, |jobs| jobs.most as u64))
        .max(build.fixed_jobs as u64);
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    let bytes = jobs.saturating_mul(JOB_BYTES).saturating_add(BUILD_BYTES);
    claims.push(Claim { id, since: now, bytes, process: None });
    BuildClaim(Some(id))
}
