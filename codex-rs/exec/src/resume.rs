use std::path::Path;

use codex_app_server_client::InProcessAppServerClient;
use codex_app_server_protocol::ClientRequest;
use codex_app_server_protocol::RequestId;
use codex_app_server_protocol::Thread as AppServerThread;
use codex_app_server_protocol::ThreadListParams;
use codex_app_server_protocol::ThreadListResponse;
use codex_app_server_protocol::ThreadSortKey;
use codex_app_server_protocol::ThreadSourceKind;
use codex_core::StateDbHandle;
use codex_core::config::Config;
use codex_utils_absolute_path as path_utils;
use uuid::Uuid;

use crate::server::send_request_with_response;

fn all_thread_source_kinds() -> Vec<ThreadSourceKind> {
    vec![
        ThreadSourceKind::Cli,
        ThreadSourceKind::VsCode,
        ThreadSourceKind::Exec,
        ThreadSourceKind::AppServer,
        ThreadSourceKind::SubAgent,
        ThreadSourceKind::SubAgentReview,
        ThreadSourceKind::SubAgentCompact,
        ThreadSourceKind::SubAgentThreadSpawn,
        ThreadSourceKind::SubAgentOther,
        ThreadSourceKind::Unknown,
    ]
}

fn latest_thread_cwd(thread: &AppServerThread) -> &Path {
    // The shared summary reduces both TurnContext and accepted settings updates.
    thread.cwd.as_path()
}

fn resume_candidate_accepts_direct_input(thread: &AppServerThread) -> bool {
    codex_protocol::protocol::SessionSource::from(thread.source.clone()).accepts_direct_user_input()
}

fn cwds_match(current_cwd: &Path, session_cwd: &Path) -> bool {
    path_utils::paths_match_after_normalization(current_cwd, session_cwd)
}

fn last_resumable_thread_in_page(
    threads: Vec<AppServerThread>,
    cwd: &Path,
    all: bool,
    cwd_filtered_out: &mut bool,
    ineligible_filtered_out: &mut bool,
) -> Option<String> {
    for thread in threads {
        if !all && !cwds_match(cwd, latest_thread_cwd(&thread)) {
            *cwd_filtered_out = true;
            continue;
        }
        if !resume_candidate_accepts_direct_input(&thread) {
            *ineligible_filtered_out = true;
            continue;
        }
        return Some(thread.id);
    }
    None
}

pub(super) async fn resolve_resume_thread_id(
    client: &InProcessAppServerClient,
    config: &Config,
    state_db: Option<&StateDbHandle>,
    args: &crate::cli::ResumeArgs,
) -> anyhow::Result<String> {
    if args.last {
        let mut cursor = None;
        let mut cwd_filtered_out = false;
        let mut ineligible_filtered_out = false;
        loop {
            let response: ThreadListResponse = send_request_with_response(
                client,
                ClientRequest::ThreadList {
                    request_id: RequestId::Integer(0),
                    params: ThreadListParams {
                        project_id: None,
                        cursor,
                        limit: Some(100),
                        sort_key: Some(ThreadSortKey::UpdatedAt),
                        sort_direction: None,
                        source_kinds: Some(all_thread_source_kinds()),
                        archived: Some(false),
                        parent_thread_id: None,
                        ancestor_thread_id: None,
                        cwd: None,
                        search_term: None,
                    },
                },
                "thread/list",
            )
            .await
            .map_err(anyhow::Error::msg)?;
            if let Some(id) = last_resumable_thread_in_page(
                response.data,
                config.cwd.as_path(),
                args.all,
                &mut cwd_filtered_out,
                &mut ineligible_filtered_out,
            ) {
                return Ok(id);
            }
            let Some(next_cursor) = response.next_cursor else {
                if cwd_filtered_out {
                    anyhow::bail!(
                        "resumable sessions were found, but none match the current working directory `{}`; use --all to ignore the working-directory filter",
                        config.cwd.display()
                    );
                }
                if ineligible_filtered_out {
                    anyhow::bail!(
                        "no eligible resumable session found: spawned workers do not accept direct user input"
                    );
                }
                anyhow::bail!("no eligible resumable session found");
            };
            cursor = Some(next_cursor);
        }
    }

    let Some(session_id) = args.session_id.as_deref() else {
        anyhow::bail!("resume requires a session ID or name, or the --last flag");
    };
    if Uuid::parse_str(session_id).is_ok() {
        return Ok(session_id.to_string());
    }
    let mut cwd_filtered_out = false;
    if let Some(state_db) = state_db {
        if !state_db.await_thread_index().await {
            anyhow::bail!("thread index coverage is incomplete or unavailable");
        }
        let titled_threads = state_db
            .find_threads_by_exact_title(session_id, &[], /*archived_only*/ false)
            .await?;
        for thread in titled_threads {
            // A first-message fallback is not a thread name.
            if thread.thread_name() != Some(session_id) {
                continue;
            }
            if args.all || cwds_match(config.cwd.as_path(), &thread.cwd) {
                return Ok(thread.id.to_string());
            }
            cwd_filtered_out = true;
        }
    }

    let mut cursor = None;
    loop {
        let response: ThreadListResponse = send_request_with_response(
            client,
            ClientRequest::ThreadList {
                request_id: RequestId::Integer(0),
                params: ThreadListParams {
                    project_id: None,
                    cursor,
                    limit: Some(100),
                    sort_key: Some(ThreadSortKey::UpdatedAt),
                    sort_direction: None,
                    source_kinds: Some(all_thread_source_kinds()),
                    archived: Some(false),
                    parent_thread_id: None,
                    ancestor_thread_id: None,
                    cwd: None,
                    search_term: Some(session_id.to_string()),
                },
            },
            "thread/list",
        )
        .await
        .map_err(anyhow::Error::msg)?;
        for thread in response.data {
            if thread.name.as_deref() != Some(session_id) {
                continue;
            }
            if args.all || cwds_match(config.cwd.as_path(), latest_thread_cwd(&thread)) {
                return Ok(thread.id);
            }
            cwd_filtered_out = true;
        }
        let Some(next_cursor) = response.next_cursor else {
            if cwd_filtered_out {
                anyhow::bail!(
                    "a resumable session named `{session_id}` was found, but it does not match the current working directory `{}`; use --all to ignore the working-directory filter",
                    config.cwd.display()
                );
            }
            anyhow::bail!("no resumable session named `{session_id}` found");
        };
        cursor = Some(next_cursor);
    }
}
