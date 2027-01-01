//! Owns telling the user that a turn without new text is still working, and on what.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tokio_util::sync::DropGuard;

use crate::output_item_completion::last_visible_text;
use crate::responses_retry::provider_wait;
use crate::session::session::Session;
use crate::session::turn_context::TurnContext;
use crate::tools::handlers::multi_agents_v2::wait::progress::worker_wait;
use crate::unified_exec::process_inventory::command_preview;

use super::client_notice;

const LOOK_EVERY: Duration = Duration::from_secs(60);
/// The wait doubles after each line, so an hour of silence gets three of them.
const QUIET: Duration = Duration::from_secs(10 * 60);

/// Watches beside the turn until the guard is dropped. The turn never waits for it.
pub(crate) fn watch(sess: &Arc<Session>, turn_context: &Arc<TurnContext>) -> Option<DropGuard> {
    if turn_context.session_source.is_non_root_agent() {
        return None;
    }
    let ended = CancellationToken::new();
    let guard = ended.clone().drop_guard();
    let (sess, turn_context) = (Arc::clone(sess), Arc::clone(turn_context));
    tokio::spawn(async move {
        let mut last_text = last_visible_text(&turn_context);
        let mut wait = QUIET;
        let mut commands = Commands::default();
        while ended.run_until_cancelled(tokio::time::sleep(LOOK_EVERY)).await.is_some() {
            commands.look(&sess, &turn_context).await;
            let text = last_visible_text(&turn_context);
            if text != last_text {
                last_text = text;
                wait = QUIET;
            }
            let quiet = last_text.elapsed();
            if quiet < wait || awaits_user(&sess).await || ended.is_cancelled() {
                continue;
            }
            wait *= 2;
            let status = provider_wait(&turn_context)
                .or_else(|| worker_wait(&turn_context, minutes))
                .unwrap_or_else(|| commands.status(quiet));
            client_notice::show(&sess, &turn_context, status).await;
        }
    });
    Some(guard)
}

/// A turn that waits for an answer from the user is not working.
async fn awaits_user(sess: &Session) -> bool {
    let turn_state = sess.active_turn.lock().await.as_ref().map(|turn| Arc::clone(&turn.turn_state));
    match turn_state {
        Some(turn_state) => turn_state.lock().await.awaits_user(),
        None => false,
    }
}

/// The running commands that this turn started, with the time each was first seen.
#[derive(Default)]
struct Commands(HashMap<u32, (Instant, String)>);

impl Commands {
    async fn look(&mut self, sess: &Session, turn_context: &TurnContext) {
        let owner = &sess.services.unified_exec_manager;
        let mut running = HashMap::new();
        for process in owner.list_processes().await {
            let Ok(id) = process.process_id.parse::<u32>() else { continue };
            if let Some(known) = self.0.remove(&id) {
                running.insert(id, known);
            } else if owner.process_identity(id).await
                .is_some_and(|(_, turn)| turn.as_deref() == Some(turn_context.sub_id.as_str()))
            {
                let command = process.command.split_whitespace().collect::<Vec<_>>().join(" ");
                running.insert(id, (Instant::now(), command_preview(&command).replace('`', "'")));
            }
        }
        self.0 = running;
    }

    /// Names the newest command: an older one is often a server that the turn keeps.
    fn status(&self, quiet: Duration) -> String {
        let Some((id, (since, command))) = self.0.iter().max_by_key(|(id, (since, _))| (*since, **id)) else {
            return format!("Still working. There was nothing new to show for {}.", minutes(quiet));
        };
        let others = match self.0.keys().filter(|other| *other != id).count() {
            0 => String::new(),
            1 => " One other command is running too.".to_owned(),
            more => format!(" {more} other commands are running too."),
        };
        format!("Still working. `{command}` has been running for {}.{others}", minutes(since.elapsed()))
    }
}

fn minutes(time: Duration) -> String {
    match time.as_secs() / 60 {
        0 | 1 => "about a minute".to_owned(),
        minutes => format!("about {minutes} minutes"),
    }
}
