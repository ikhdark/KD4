//! Finishes in the background what an accepted archive or unarchive could not do for descendants.

use super::ThreadRequestProcessor;
use crate::request_processors::Duration;
use crate::request_processors::ThreadId;
use tracing::Instrument;

const FIRST_DELAY: Duration = Duration::from_secs(1);
const LONGEST_DELAY: Duration = Duration::from_secs(5 * 60);
/// How long one attempt waits for a descendant to stop. It holds no permit meanwhile.
const STOP_WAIT: Duration = Duration::from_secs(30);

#[derive(Clone, Copy)]
pub(super) enum SubtreeFollowUp {
    Archive,
    Unarchive,
}

impl ThreadRequestProcessor {
    pub(super) fn follow_up_subtree(
        &self,
        root: ThreadId,
        mut descendants: Vec<ThreadId>,
        follow_up: SubtreeFollowUp,
    ) {
        if descendants.is_empty() {
            return;
        }
        let processor = self.clone();
        tokio::spawn(
            async move {
                let mut delay = FIRST_DELAY;
                while !descendants.is_empty() {
                    // Shutdown waits for every tracked task, so only the attempt is tracked.
                    tokio::time::sleep(delay).await;
                    delay = (delay * 2).min(LONGEST_DELAY);
                    if processor.background_tasks.is_closed() {
                        return;
                    }
                    let attempt = processor.clone();
                    let Ok(left) = processor
                        .background_tasks
                        .spawn(async move { attempt.follow_up_once(root, descendants, follow_up).await })
                        .await
                    else {
                        return;
                    };
                    descendants = left;
                }
            }
            .instrument(tracing::Span::current()),
        );
    }

    async fn follow_up_once(
        &self,
        root: ThreadId,
        descendants: Vec<ThreadId>,
        follow_up: SubtreeFollowUp,
    ) -> Vec<ThreadId> {
        match follow_up {
            SubtreeFollowUp::Archive => {
                let deadline = tokio::time::Instant::now() + STOP_WAIT;
                let (mut stopped, mut stopping) = (Vec::new(), Vec::new());
                for thread_id in descendants {
                    // Only a descendant that the archive already told to stop is waited for.
                    if let Ok(thread) = self.thread_manager.get_thread(thread_id).await
                        && !thread.is_running()
                        && !self.wait_for_stopping_thread(&thread, deadline).await
                    {
                        stopping.push(thread_id);
                    } else {
                        stopped.push(thread_id);
                    }
                }
                if !stopped.is_empty() {
                    stopping.extend(self.archive_left_over(root, &stopped).await);
                }
                stopping
            }
            SubtreeFollowUp::Unarchive => self.unarchive_left_over(root, &descendants).await,
        }
    }
}
