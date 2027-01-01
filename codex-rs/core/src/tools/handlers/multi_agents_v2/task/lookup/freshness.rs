//! Recheck report sources only on an authorized retrieval, outside the store transaction.

use codex_agent_task_store::AgentReceipt;
use codex_utils_path_uri::PathUri;
use serde::Serialize;

use crate::tools::context::ToolInvocation;
use crate::tools::handlers::checksum_file::checksum_source;

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
enum Revision {
    Current,
    Changed,
    Unavailable,
}

#[derive(Debug, Default, Serialize)]
pub(in super::super) struct Counts {
    current: usize,
    changed: usize,
    unavailable: usize,
}

#[derive(Debug, Default, Serialize)]
pub(in super::super) struct SourceFreshness {
    #[serde(flatten)]
    pub(in super::super) counts: Counts,
    /// In the exact order of receipt.report_reads.sources. Counts also
    /// include sources omitted by the bound or absent from a legacy seal.
    by_source: Vec<Revision>,
}

impl SourceFreshness {
    pub(super) async fn observe(
        invocation: &ToolInvocation,
        receipt: Option<&AgentReceipt>,
    ) -> Option<Self> {
        let reads = receipt?.report_reads.as_ref()?;
        let mut report = Self::default();
        report.counts.unavailable = reads.files.saturating_sub(reads.sources().len());
        for (uri, expected) in reads.sources() {
            let digest = async {
                if invocation.cancellation_token.is_cancelled() { return None; }
                let path = PathUri::parse(uri).ok()?.inferred_native_path_string();
                let digest = checksum_source(invocation, &path).await.ok()?;
                (PathUri::from_host_native_path(&digest.path).ok()?.to_string() == uri)
                    .then_some(digest.sha256)
            }.await;
            let state = match digest {
                Some(hash) if hash == expected => {
                    report.counts.current += 1;
                    Revision::Current
                }
                Some(_) => {
                    report.counts.changed += 1;
                    Revision::Changed
                }
                None => {
                    report.counts.unavailable += 1;
                    Revision::Unavailable
                }
            };
            report.by_source.push(state);
        }
        Some(report)
    }
}
