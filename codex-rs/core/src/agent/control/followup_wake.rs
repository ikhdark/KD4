//! Owns whether a parent turn may still wake a child.

use std::sync::Arc;
use std::sync::Weak;

use codex_protocol::ThreadId;

use crate::agent::registry::AgentRegistry;

/// Ephemeral authority belonging to a single running parent turn. The lock
/// orders sealing against final child installation; it is never held over I/O.
#[derive(Debug, Default)]
pub(crate) struct FollowupTurn(std::sync::Mutex<FollowupTurnState>);

#[derive(Debug, Default)]
pub(crate) struct FollowupTurnState {
    sealed: bool,
    wakes: Vec<Weak<FollowupWake>>,
}

/// A scheduling lease, not part of the durable envelope. The parent
/// can revoke it even while the receiver is admitting or transferring mail.
#[derive(Debug)]
pub(crate) struct FollowupWake {
    owner: Option<Arc<FollowupTurn>>,
    registry: Weak<AgentRegistry>,
    parent: ThreadId,
    child: ThreadId,
    started_turn: std::sync::Mutex<Option<String>>,
}

impl FollowupTurn {
    fn lock(&self) -> std::sync::MutexGuard<'_, FollowupTurnState> {
        self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn track(&self, wake: &Arc<FollowupWake>) {
        let mut state = self.lock();
        if !state.sealed {
            state.wakes.retain(|wake| wake.strong_count() != 0);
            // A weak in-flight proposal lets ordinary failure remember the
            // possibility of admission. Only fresh mail may hold/install it.
            state.wakes.push(Arc::downgrade(wake));
        }
    }

    pub(crate) fn has_work(&self) -> bool {
        self.lock().wakes.iter().any(|wake| wake.strong_count() != 0)
    }

    pub(crate) fn seal(&self) -> bool {
        !std::mem::replace(&mut self.lock().sealed, true)
    }

    pub(crate) fn started_wakes(&self) -> Vec<(ThreadId, String, Arc<FollowupWake>)> {
        let state = self.lock();
        debug_assert!(state.sealed);
        state.wakes.iter().filter_map(Weak::upgrade).filter_map(|wake| {
            let turn = wake.started_turn.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()?;
            Some((wake.child, turn, wake))
        }).collect()
    }
}

impl FollowupWake {
    pub(crate) fn new(
        owner: Option<Arc<FollowupTurn>>,
        registry: &Arc<AgentRegistry>,
        parent: ThreadId,
        child: ThreadId,
    ) -> Arc<Self> {
        let wake = Arc::new(Self {
            owner,
            registry: Arc::downgrade(registry),
            parent,
            child,
            started_turn: Default::default(),
        });
        if let Some(owner) = &wake.owner {
            owner.track(&wake);
        }
        wake
    }

    pub(crate) fn is_direct_child(&self) -> bool {
        self.registry.upgrade().is_some_and(|registry| {
            registry.is_direct_spawn_child(self.parent, self.child)
        })
    }

    pub(crate) fn can_start(&self) -> bool {
        self.owner.as_ref().is_some_and(|owner| !owner.lock().sealed)
            && self.is_direct_child()
    }

    // Keep the guard through actual task installation and validation commit.
    pub(crate) fn install(&self, turn_id: &str) -> Option<std::sync::MutexGuard<'_, FollowupTurnState>> {
        let state = self.owner.as_ref()?.lock();
        if state.sealed || !self.registry.upgrade()?.record_followup_start(self.parent, self.child)
        {
            return None;
        }
        *self.started_turn.lock().unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some(turn_id.to_owned());
        Some(state)
    }
}
