//! Cloud task creation, lookup, and task-specific route validation.

use super::Client;
use super::PathStyle;
use super::RequestError;
use super::backend_request_base;
use super::backend_route_url;
use crate::types::CodeTaskDetailsResponse;
use crate::types::PaginatedListTaskListItem;
use crate::types::TurnAttemptsSiblingTurnsResponse;
use anyhow::Result;
use http::Method;
use http::StatusCode;
use http::header::CONTENT_TYPE;
use http::header::HeaderValue;
use std::fmt;

/// A task POST can have succeeded without returning a usable task ID.
#[derive(Debug)]
pub enum CreateTaskError {
    Request(RequestError),
    /// Reconcile with the backend before attempting another creation.
    OutcomeUnknown(anyhow::Error),
}

impl fmt::Display for CreateTaskError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Request(error) => write!(f, "{error}"),
            Self::OutcomeUnknown(error) => write!(
                f,
                "Task creation outcome unknown; check for an existing task before retrying: {error}"
            ),
        }
    }
}

impl std::error::Error for CreateTaskError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Request(error) => Some(error),
            Self::OutcomeUnknown(error) => Some(error.as_ref()),
        }
    }
}

/// Build the task details URL with the same routing and ID validation as Client.
pub fn task_details_url(base_url: &str, task_id: &str) -> Result<String> {
    let base_url = backend_request_base(base_url).map_err(|message| anyhow::anyhow!(message))?;
    let style = PathStyle::from_url(&base_url);
    task_url(&base_url, style, task_id, None).map(Into::into)
}

fn valid_task_id(task_id: &str) -> bool {
    !matches!(task_id, "" | "." | "..")
}

fn task_url(
    base_url: &url::Url,
    style: PathStyle,
    task_id: &str,
    sibling_turn_id: Option<&str>,
) -> Result<url::Url> {
    anyhow::ensure!(
        valid_task_id(task_id),
        "Task ID must not be empty or a URL dot segment"
    );
    if let Some(turn_id) = sibling_turn_id {
        anyhow::ensure!(
            !matches!(turn_id, "" | "." | ".."),
            "Turn ID must not be empty or a URL dot segment"
        );
        backend_route_url(
            base_url,
            style,
            ["tasks", task_id, "turns", turn_id, "sibling_turns"],
        )
    } else {
        backend_route_url(base_url, style, ["tasks", task_id])
    }
}

impl Client {
    pub async fn list_tasks(
        &self,
        limit: Option<i32>,
        task_filter: Option<&str>,
        environment_id: Option<&str>,
        cursor: Option<&str>,
    ) -> Result<PaginatedListTaskListItem> {
        let url = self.list_tasks_url(limit, task_filter, environment_id, cursor)?;
        let url = url.as_str();
        let req = self.request(Method::GET, url).headers(self.headers()?);
        let (body, ct) = self.exec_request(req, "GET", url).await?;
        self.decode_json::<PaginatedListTaskListItem>(url, &ct, &body)
    }

    pub async fn list_cloud_environments(
        &self,
        repo: Option<(&str, &str)>,
    ) -> Result<Vec<crate::CloudEnvironment>> {
        let mut url = self.route_url("environments")?;
        if let Some((owner, repo)) = repo {
            url.path_segments_mut().map_err(|_| anyhow::anyhow!("invalid environment base URL"))?
                .extend(["by-repo", "github", owner, repo]);
        }
        let url = url.as_str();
        let req = self.request(Method::GET, url).headers(self.headers()?);
        let (body, ct) = self.exec_request_detailed(req, "GET", url).await?;
        self.decode_json(url, &ct, &body)
    }

    fn list_tasks_url(
        &self,
        limit: Option<i32>,
        task_filter: Option<&str>,
        environment_id: Option<&str>,
        cursor: Option<&str>,
    ) -> Result<url::Url> {
        let mut url = self.route_url("tasks/list")?;
        if limit.is_none() && task_filter.is_none() && environment_id.is_none() && cursor.is_none()
        {
            return Ok(url);
        }
        {
            let mut query = url.query_pairs_mut();
            if let Some(limit) = limit {
                query.append_pair("limit", &limit.to_string());
            }
            if let Some(task_filter) = task_filter {
                query.append_pair("task_filter", task_filter);
            }
            if let Some(cursor) = cursor {
                query.append_pair("cursor", cursor);
            }
            if let Some(environment_id) = environment_id {
                query.append_pair("environment_id", environment_id);
            }
        }
        Ok(url)
    }

    pub async fn get_task_details(&self, task_id: &str) -> Result<CodeTaskDetailsResponse> {
        let (parsed, _body, _ct) = self.get_task_details_with_body(task_id).await?;
        Ok(parsed)
    }

    pub async fn get_task_details_with_body(
        &self,
        task_id: &str,
    ) -> Result<(CodeTaskDetailsResponse, String, String)> {
        let url = task_url(self.base_url()?, self.path_style, task_id, None)?;
        let url = url.as_str();
        let req = self.request(Method::GET, url).headers(self.headers()?);
        let (body, ct) = self.exec_request(req, "GET", url).await?;
        let parsed: CodeTaskDetailsResponse = self.decode_json(url, &ct, &body)?;
        parsed.validate_task_id(task_id)?;
        Ok((parsed, body, ct))
    }

    pub async fn list_sibling_turns(
        &self,
        task_id: &str,
        turn_id: &str,
    ) -> Result<TurnAttemptsSiblingTurnsResponse> {
        let url = task_url(self.base_url()?, self.path_style, task_id, Some(turn_id))?;
        let url = url.as_str();
        let req = self.request(Method::GET, url).headers(self.headers()?);
        let (body, ct) = self.exec_request(req, "GET", url).await?;
        self.decode_json::<TurnAttemptsSiblingTurnsResponse>(url, &ct, &body)
    }

    /// Create a new task (user turn) by POSTing to the appropriate backend path
    /// based on `path_style`. Returns the created task id.
    pub async fn create_task(
        &self,
        request_body: serde_json::Value,
    ) -> std::result::Result<String, CreateTaskError> {
        let url = self
            .route_url("tasks")
            .map_err(|error| CreateTaskError::Request(error.into()))?;
        let url = url.as_str();
        let req = self
            .request(Method::POST, url)
            .headers(self.headers().map_err(CreateTaskError::Request)?)
            .header(CONTENT_TYPE, HeaderValue::from_static("application/json"))
            .json(&request_body);
        let (body, ct) = self.exec_request_detailed(req, "POST", url).await.map_err(|error| {
            // A send error used here can occur after transmission. Neither a
            // lost response nor a gateway error establishes that creation failed.
            if matches!(error, RequestError::Other(_) | RequestError::IncompleteResponse { .. })
                || error.status().is_some_and(|status| {
                    status.is_server_error() || status.is_redirection()
                        || status == StatusCode::REQUEST_TIMEOUT
                })
            {
                CreateTaskError::OutcomeUnknown(error.into())
            } else {
                CreateTaskError::Request(error)
            }
        })?;
        let value = self.decode_json::<serde_json::Value>(url, &ct, &body)
            .map_err(CreateTaskError::OutcomeUnknown)?;
        let id = value.get("task")
            .and_then(|task| task.get("id"))
            .and_then(serde_json::Value::as_str)
            .or_else(|| value.get("id").and_then(serde_json::Value::as_str));
        match id {
            Some(id) if valid_task_id(id) && !id.trim().is_empty() => Ok(id.to_owned()),
            Some(_) => Err(CreateTaskError::OutcomeUnknown(anyhow::anyhow!(
                "POST returned an unusable task ID"
            ))),
            None => Err(CreateTaskError::OutcomeUnknown(anyhow::anyhow!(
                "POST succeeded but no task id found; content-type={ct}; body_bytes={}",
                body.len()
            ))),
        }
    }
}
