//! Bounded, optional seven-day provider allowance history for signed-in account reads.

use super::Client;
use serde::Deserialize;

#[derive(Deserialize)]
pub struct PlanHistory {
    pub data_as_of: Option<String>,
    pub coverage_start: Option<String>,
    pub coverage_complete: bool,
    pub approximate: Option<bool>,
    pub boundary_tolerance_seconds: Option<u32>,
    pub periods: Vec<PlanPeriod>,
}

#[derive(Deserialize)]
pub struct PlanPeriod {
    pub window_minutes: u32,
    pub plan_type: String,
    pub starts_at: String,
    pub ends_at: String,
    pub accounting_complete: bool,
    pub used_basis_points: Option<f64>,
    breakdowns: Option<serde_json::Value>,
}

impl PlanPeriod {
    /// Model rows span efforts and tiers; they are not individual task debits.
    pub fn astra_basis_points(&self) -> Option<f64> {
        let mut models = self.breakdowns.as_ref()?.as_array()?.iter()
            .filter(|group| group["dimension"] == "model");
        let mut rows = models.next()?["rows"].as_array()?.iter()
            .filter(|row| row["key"] == "gpt-6.3-astra");
        let bp = rows.next()?["basis_points"].as_f64()?;
        (models.next().is_none() && rows.next().is_none() && bp.is_finite() && bp >= 0.0)
            .then_some(bp)
    }
}

impl Client {
    /// No redirects, login recovery, or error body logging for optional history.
    pub async fn get_plan_history(&self) -> Option<PlanHistory> {
        let mut url = self.route_url("usage/plan_limit_history").ok()?;
        if url.scheme() != "https" || !url.username().is_empty() || url.password().is_some()
            || url.port().is_some() || !url.host_str().is_some_and(codex_http_client::is_allowed_chatgpt_host)
        {
            return None;
        }
        url.query_pairs_mut().append_pair("days", "7");
        let request = self.request(http::Method::GET, url.as_str())
            .headers(self.headers().ok()?).redirect_filter(|_| false);
        let read = async {
            let mut response = codex_http_client::with_dispatch_guard(
                self.auth_provider.dispatch_guard(), request.send(),
            ).await.ok()?;
            if !response.status().is_success() {
                return None;
            }
            let mut body = Vec::new();
            while let Some(chunk) = response.chunk().await.ok()? {
                if body.len().checked_add(chunk.len())? > 4 * 1024 * 1024 {
                    return None;
                }
                body.extend_from_slice(&chunk);
            }
            self.auth_provider.validate_auth_scope().ok()?;
            serde_json::from_slice(&body).ok()
        };
        tokio::time::timeout(std::time::Duration::from_secs(3), read).await.ok()?
    }
}
