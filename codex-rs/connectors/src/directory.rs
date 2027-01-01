//! Directory wire format and public/workspace pagination.

use std::collections::HashMap;
use std::collections::HashSet;
use std::future::Future;
use std::sync::Mutex as StdMutex;

use serde::Deserialize;

use crate::AppBranding;
use crate::AppInfo;
use crate::AppMetadata;

mod apps;
pub(super) mod budget;
pub(super) mod cache;
pub(super) mod refresh;

#[derive(Debug, Deserialize)]
pub struct DirectoryListResponse {
    #[serde(deserialize_with = "readable_apps")]
    apps: Vec<DirectoryApp>,
    next_token: Option<String>,
}

/// Decodes each row on its own, so that one unreadable app does not hide the others.
fn readable_apps<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Vec<DirectoryApp>, D::Error> {
    let rows = Vec::<serde_json::Value>::deserialize(deserializer)?;
    Ok(rows
        .into_iter()
        .filter_map(|row| {
            serde_json::from_value(row)
                .inspect_err(|err| tracing::warn!(error = %err, "skipping an unreadable connector directory row"))
                .ok()
        })
        .collect())
}

/// The rows read so far. They outlive a listing that a limit or an error ends early.
#[derive(Default)]
pub(super) struct DirectoryRows {
    public: Vec<DirectoryApp>,
    workspace: Vec<DirectoryApp>,
}

impl DirectoryRows {
    // Keep public-before-workspace precedence regardless of completion order.
    pub(super) fn into_connectors(mut self) -> Vec<AppInfo> {
        self.public.extend(self.workspace);
        apps::directory_connectors(self.public)
    }
}

/// Connector-directory response row; the directory spells its own keys in snake_case.
#[derive(Debug, Deserialize, Clone)]
pub struct DirectoryApp {
    id: String,
    name: String,
    description: Option<String>,
    app_metadata: Option<AppMetadata>,
    branding: Option<AppBranding>,
    labels: Option<HashMap<String, String>>,
    logo_url: Option<String>,
    logo_url_dark: Option<String>,
    icon_assets: Option<HashMap<String, String>>,
    icon_dark_assets: Option<HashMap<String, String>>,
    distribution_channel: Option<String>,
    visibility: Option<String>,
}

pub(super) async fn fetch_directory<F, Fut>(
    is_workspace_account: bool,
    fetch_page: &mut F,
    rows: &StdMutex<DirectoryRows>,
) -> anyhow::Result<()>
where
    F: FnMut(String) -> Fut,
    Fut: Future<Output = anyhow::Result<DirectoryListResponse>>,
{
    let add_public = |apps| lock_rows(rows).public.extend(apps);
    if is_workspace_account {
        let workspace_page =
            fetch_page("/connectors/directory/list_workspace?external_logos=true".to_string());
        // Share only synchronous future construction, never a lock across await.
        // Both pagination chains run in this task and are dropped together on error
        // or cancellation. The mutex preserves Send for mutable fetch callbacks.
        let fetch_page = StdMutex::new(fetch_page);
        let fetch_page = |path| {
            fetch_page
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)(path)
        };
        let workspace_listing = async {
            list_directory_pages(
                &mut &fetch_page,
                "/connectors/directory/list_workspace",
                workspace_page.await?,
                |apps| lock_rows(rows).workspace.extend(apps),
            )
            .await
        };
        let mut public_fetch = &fetch_page;
        tokio::try_join!(
            list_directory_connectors(&mut public_fetch, add_public),
            workspace_listing
        )?;
        Ok(())
    } else {
        list_directory_connectors(fetch_page, add_public).await
    }
}

fn lock_rows(rows: &StdMutex<DirectoryRows>) -> std::sync::MutexGuard<'_, DirectoryRows> {
    rows.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

async fn list_directory_connectors<F, Fut>(
    fetch_page: &mut F,
    add_rows: impl Fn(Vec<DirectoryApp>),
) -> anyhow::Result<()>
where
    F: FnMut(String) -> Fut,
    Fut: Future<Output = anyhow::Result<DirectoryListResponse>>,
{
    let response = fetch_page("/connectors/directory/list?external_logos=true".to_string()).await?;
    list_directory_pages(fetch_page, "/connectors/directory/list", response, add_rows).await
}

async fn list_directory_pages<F, Fut>(
    fetch_page: &mut F,
    directory_path: &str,
    mut response: DirectoryListResponse,
    add_rows: impl Fn(Vec<DirectoryApp>),
) -> anyhow::Result<()>
where
    F: FnMut(String) -> Fut,
    Fut: Future<Output = anyhow::Result<DirectoryListResponse>>,
{
    let mut seen_tokens = HashSet::new();
    loop {
        add_rows(
            response
                .apps
                .into_iter()
                .filter(|app| !is_hidden_directory_app(app))
                .collect(),
        );
        // Continuation tokens are opaque; only the absent or empty value ends listing.
        let Some(token) = response.next_token.filter(|token| !token.is_empty()) else {
            break;
        };
        anyhow::ensure!(
            seen_tokens.insert(token.clone()),
            "connector directory returned a repeated pagination token"
        );
        let encoded_token = urlencoding::encode(&token);
        response = fetch_page(format!(
            "{directory_path}?token={encoded_token}&external_logos=true"
        ))
        .await?;
    }
    Ok(())
}

fn is_hidden_directory_app(app: &DirectoryApp) -> bool {
    matches!(app.visibility.as_deref(), Some("HIDDEN"))
}
