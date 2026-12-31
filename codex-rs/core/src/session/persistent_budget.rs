//! Owns Persistent's advisory clock, renewals and shared root-turn cost balance.

use super::model_usage::UsageOrigin;
use super::session::Session;
use super::turn_context::TurnContext;
use crate::context_manager::is_user_turn_boundary;
use chrono::DateTime;
use chrono::Utc;
use codex_context_fragments::ContextualUserFragment;
use codex_context_fragments::RenderedContextFragment;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::openai_models::PersistentCostBudget;
use codex_protocol::openai_models::PersistentTurnBudget;
use codex_protocol::protocol::TokenUsage;
use std::sync::Arc;
use std::sync::Mutex;

const TIME_INTRO: &str = "It is";
const TIME_OPEN: &str = "<current_time_reminder>";
const TIME_CLOSE: &str = "</current_time_reminder>";
const BALANCE_OPEN: &str = "<budget_reminder>";
const BALANCE_CLOSE: &str = "</budget_reminder>";
const REMAINING: &str = "cost units remaining in budget.";
const SMALL_BALANCE: &str = "Less than 0.001";
const TIME_FORMAT: &str = "%Y-%m-%d %H:%M:%S UTC";

#[derive(Default)]
struct Spending {
    renewed: Option<DateTime<Utc>>,
    prefill: i64,
    decode: i64,
    incomplete: bool,
}

struct Account {
    start: DateTime<Utc>,
    prices: Option<PersistentCostBudget>,
    spending: Mutex<Spending>,
}

// The balance is shared; each agent has its own opening prompt exemption.
struct TurnAccount(Arc<Account>);
struct SeenPrompt;

impl Account {
    fn remaining(&self, spending: &Spending, now: DateTime<Utc>) -> Option<f64> {
        let prices = self.prices.as_ref()?;
        if spending.incomplete {
            return None;
        }
        let start = spending.renewed.unwrap_or(self.start);
        let seconds = (now - start).num_milliseconds().max(0) as f64 / 1000.0;
        let spent = seconds * prices.cost_per_second.as_f64()?
            + spending.prefill as f64 * prices.cost_per_prefill_token.as_f64()?
            + spending.decode as f64 * prices.cost_per_decode_token.as_f64()?;
        let balance = prices.initial_budget.as_f64()? - spent;
        balance.is_finite().then(|| balance.max(0.0))
    }
}

impl TurnContext {
    pub(super) fn persistent(&self) -> bool {
        self.effective_reasoning_effort().is_some_and(|effort| effort.is_persistent())
    }

    pub(super) fn persistent_turn_budget(&self) -> Option<&PersistentTurnBudget> {
        if self.session_source.is_non_root_agent() || !self.persistent() {
            return None;
        }
        self.model_info.model_messages.as_ref()?.persistent_turn_budget.as_ref()
    }

    pub(crate) fn start_persistent_budget(&self, start_ms: i64) {
        if self.session_source.is_non_root_agent() {
            return;
        }
        let Some(messages) = self.model_info.model_messages.as_ref() else { return };
        let prices = messages.persistent_cost_budget.as_ref().filter(|_| self.persistent());
        if prices.is_none() && messages.persistent_turn_budget.is_none() {
            return;
        }
        let Some(start) = DateTime::from_timestamp(start_ms / 1000, 0) else { return };
        self.extension_data.get_or_init(|| TurnAccount(Arc::new(Account {
            start,
            prices: prices.cloned(),
            spending: Mutex::default(),
        })));
    }

    // Called only after the existing worker binding verified parent and root-turn identity.
    pub(crate) fn inherit_persistent_budget(&self, root: &Self) {
        if let Some(account) = root.extension_data.get::<TurnAccount>()
            && account.0.prices.is_some()
        {
            self.extension_data.get_or_init(|| TurnAccount(Arc::clone(&account.0)));
        }
    }

    pub(super) fn charge_persistent_usage(&self, origin: UsageOrigin, usage: &TokenUsage) {
        let Some(account) = self.extension_data.get::<TurnAccount>() else { return };
        if account.0.prices.is_none() {
            return;
        }
        let mut spent = account.0.spending.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let opening = match origin {
            UsageOrigin::Sampling | UsageOrigin::FailedSampling => {
                self.extension_data.insert(SeenPrompt).is_none()
            }
            UsageOrigin::Compaction => false,
            UsageOrigin::Unclassified => {
                // Interrupted delivery can lose the kind of the first receipt. Never
                // guess whether to exempt its prefill when reporting a shared balance.
                spent.incomplete |= self.extension_data.get::<SeenPrompt>().is_none();
                false
            }
        };
        if !opening {
            if let Some(prefill) = usage.known_non_cached_input() {
                spent.prefill = spent.prefill.saturating_add(prefill);
            } else {
                spent.incomplete = true;
            }
        }
        if let Some(decode) = usage.known_output() {
            spent.decode = spent.decode.saturating_add(decode.max(0));
        } else {
            spent.incomplete = true;
        }
    }

    pub(super) async fn persistent_deadline(&self, budget: &PersistentTurnBudget) -> Option<String> {
        let start = if let Some(account) = self.extension_data.get::<TurnAccount>() {
            let spending = account.0.spending.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            budget.effective_refresh_interval_seconds().and(spending.renewed).unwrap_or(account.0.start)
        } else {
            DateTime::from_timestamp(self.turn_timing_state.started_at_unix_secs().await?, 0)?
        };
        let deadline = start.checked_add_signed(chrono::TimeDelta::seconds(i64::from(budget.budget_seconds)))?;
        Some(deadline.format(TIME_FORMAT).to_string())
    }
}

#[derive(Default)]
struct LastReminder(Mutex<Option<(String, DateTime<Utc>)>>);

fn follows_input(items: &[ResponseItem]) -> bool {
    for item in items.iter().rev() {
        if let ResponseItem::Message { role, content, .. } = item
            && role == "developer"
            && matches!(content.first(), Some(ContentItem::InputText { text }) if text.starts_with(TIME_OPEN))
        {
            return false;
        }
        if is_user_turn_boundary(item) || matches!(item,
            ResponseItem::FunctionCallOutput { .. }
            | ResponseItem::CustomToolCallOutput { .. }
            | ResponseItem::ToolSearchOutput { .. }
        ) {
            return true;
        }
    }
    false
}

impl Session {
    pub(super) async fn record_persistent_reminder(&self, turn: &TurnContext, window: &str) -> std::io::Result<()> {
        let account = turn.extension_data.get::<TurnAccount>();
        let worker = turn.session_source.is_non_root_agent();
        if !(turn.persistent() || worker && account.is_some()) {
            return Ok(());
        }
        let now = Utc::now();
        let priced = account.as_ref().is_some_and(|a| a.0.prices.is_some());
        let remaining = account.as_ref().and_then(|account| {
            let account = &account.0;
            let mut spending = account.spending.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            // Only the root renews, once from now, even after several missed intervals.
            let refresh = turn.persistent_turn_budget()
                .and_then(PersistentTurnBudget::effective_refresh_interval_seconds)
                .or_else(|| account.prices.as_ref()?.refresh_interval_seconds.filter(|s| *s > 0));
            if !worker && refresh.is_some_and(|seconds| {
                (now - spending.renewed.unwrap_or(account.start)).num_seconds() >= i64::from(seconds)
            }) {
                *spending = Spending { renewed: Some(now), ..Default::default() };
            }
            account.remaining(&spending, now)
        });
        let last = turn.extension_data.get_or_init(LastReminder::default);
        let previous = last.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
        if let Some((id, time)) = previous && id == window {
            let due = if priced {
                follows_input(self.state.lock().await.history.raw_items())
            } else {
                (now - time).num_seconds() >= 1
            };
            if !due {
                return Ok(());
            }
        }

        let time = format!("{TIME_OPEN}{TIME_INTRO} {}.{TIME_CLOSE}", now.format(TIME_FORMAT));
        let mut item = ContextualUserFragment::into(RenderedContextFragment::new("developer", time));
        if let Some(balance) = remaining
            && let ResponseItem::Message { content, .. } = &mut item
        {
            let amount = if balance > 0.0 && balance < 0.001 {
                SMALL_BALANCE.to_owned()
            } else {
                format!("{balance:.3}")
            };
            content.push(ContentItem::InputText {
                text: format!("{BALANCE_OPEN}{amount} {REMAINING}{BALANCE_CLOSE}"),
            });
        }
        self.record_conversation_items(turn, &[item]).await?;
        *last.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some((window.to_owned(), now));
        Ok(())
    }
}
