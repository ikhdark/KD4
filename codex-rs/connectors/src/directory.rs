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
    apps: Vec<DirectoryApp>,
    next_token: Option<String>,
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
) -> anyhow::Result<Vec<AppInfo>>
where
    F: FnMut(String) -> Fut,
    Fut: Future<Output = anyhow::Result<DirectoryListResponse>>,
{
    let apps = if is_workspace_account {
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
            )
            .await
        };
        let mut public_fetch = &fetch_page;
        let (mut apps, workspace_apps) = tokio::try_join!(
            list_directory_connectors(&mut public_fetch),
            workspace_listing
        )?;
        // Keep public-before-workspace precedence regardless of completion order.
        apps.extend(workspace_apps);
        apps
    } else {
        list_directory_connectors(fetch_page).await?
    };
    Ok(apps::directory_connectors(apps))
}

async fn list_directory_connectors<F, Fut>(fetch_page: &mut F) -> anyhow::Result<Vec<DirectoryApp>>
where
    F: FnMut(String) -> Fut,
    Fut: Future<Output = anyhow::Result<DirectoryListResponse>>,
{
    let response = fetch_page("/connectors/directory/list?external_logos=true".to_string()).await?;
    list_directory_pages(fetch_page, "/connectors/directory/list", response).await
}

async fn list_directory_pages<F, Fut>(
    fetch_page: &mut F,
    directory_path: &str,
    mut response: DirectoryListResponse,
) -> anyhow::Result<Vec<DirectoryApp>>
where
    F: FnMut(String) -> Fut,
    Fut: Future<Output = anyhow::Result<DirectoryListResponse>>,
{
    let mut apps = Vec::new();
    let mut seen_tokens = HashSet::new();
    loop {
        apps.extend(
            response
                .apps
                .into_iter()
                .filter(|app| !is_hidden_directory_app(app)),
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
    Ok(apps)
}

fn is_hidden_directory_app(app: &DirectoryApp) -> bool {
    matches!(app.visibility.as_deref(), Some("HIDDEN"))
}
