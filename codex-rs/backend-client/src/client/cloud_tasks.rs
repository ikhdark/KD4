//! Cloud task lookup route validation.

use super::PathStyle;
use super::backend_request_base;
use super::backend_route_url;
use anyhow::Result;

pub fn task_details_url(base_url: &str, task_id: &str) -> Result<String> {
    let base_url = backend_request_base(base_url).map_err(|message| anyhow::anyhow!(message))?;
    let style = PathStyle::from_url(&base_url);
    anyhow::ensure!(
        !matches!(task_id, "" | "." | ".."),
        "Task ID must not be empty or a URL dot segment"
    );
    backend_route_url(&base_url, style, ["tasks", task_id]).map(Into::into)
}
