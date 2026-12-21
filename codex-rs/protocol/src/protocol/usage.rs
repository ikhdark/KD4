//! Token usage coverage, rate limits and metering display.

use std::fmt;
use std::str::FromStr;

use schemars::JsonSchema;
use serde::Deserialize;
use serde::Serialize;
use ts_rs::TS;

use crate::num_format::format_with_separators;

#[derive(Debug, Clone, Deserialize, Serialize, Default, PartialEq, Eq, JsonSchema, TS)]
pub struct TokenUsage {
    #[ts(type = "number")]
    pub input_tokens: i64,
    #[ts(type = "number")]
    pub cached_input_tokens: i64,
    #[ts(type = "number")]
    pub output_tokens: i64,
    #[ts(type = "number")]
    pub reasoning_output_tokens: i64,
    #[ts(type = "number")]
    pub total_tokens: i64,
    /// Known receipt sums, not a claim that unobserved provider work was free.
    /// Absent on old records: component availability is unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub coverage: Option<TokenUsageCoverage>,
    /// Delta bookkeeping for mixed legacy/current totals. Their lifetime
    /// coverage remains unknown, including to readers that do not know this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub interval_coverage: Option<Box<TokenUsageIntervalCoverage>>,
}

/// Coverage for the tracked part of a cumulative subtotal. An untracked
/// addition is an opaque subtotal, not a provider receipt.
#[derive(Debug, Clone, Copy, Deserialize, Serialize, PartialEq, Eq, JsonSchema, TS)]
pub struct TokenUsageIntervalCoverage {
    #[ts(type = "number")]
    pub untracked_additions: u64,
    pub tracked: TokenUsageCoverage,
}

impl TokenUsageIntervalCoverage {
    fn tracked(coverage: TokenUsageCoverage) -> Self {
        Self {
            untracked_additions: 0,
            tracked: coverage,
        }
    }

    fn untracked() -> Self {
        Self {
            untracked_additions: 1,
            tracked: TokenUsageCoverage {
                reported_receipts: Some(0),
                ..Default::default()
            },
        }
    }
}

/// Constant-space receipt/component coverage. Counts add and subtract with the
/// existing usage ledger, so an earlier missing receipt does not taint later turns.
#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq, JsonSchema, TS)]
pub struct TokenUsageCoverage {
    #[ts(type = "number")]
    pub receipts: u64,
    /// Whole usage objects received. None preserves legacy coverage uncertainty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number")]
    pub reported_receipts: Option<u64>,
    /// Sum of the explicitly reported cache-write input class, not an estimate.
    /// Interpret with cache_write_receipts; an absent class is never known zero.
    #[serde(default)]
    #[ts(type = "number")]
    #[schemars(range(min = 0))]
    pub cache_write_input_tokens: i64,
    #[serde(default)]
    #[ts(type = "number")]
    pub cache_write_receipts: u64,
    #[ts(type = "number")]
    pub input_tokens: u64,
    #[ts(type = "number")]
    pub cached_input_tokens: u64,
    #[ts(type = "number")]
    pub output_tokens: u64,
    #[ts(type = "number")]
    pub reasoning_output_tokens: u64,
    #[ts(type = "number")]
    pub total_tokens: u64,
    #[ts(type = "number")]
    pub invalid_receipts: u64,
    pub saturated: bool,
}

impl TokenUsageCoverage {
    fn discard_negative_cache_write(&mut self) {
        if self.cache_write_input_tokens < 0 {
            self.cache_write_input_tokens = 0;
            self.cache_write_receipts = 0;
            self.invalid_receipts = self.invalid_receipts.max(1);
        }
    }

    pub fn add_assign(&mut self, other: &Self) {
        // Coverage also has callers that combine receipts independently of TokenUsage.
        self.discard_negative_cache_write();
        let normalized_other = (other.cache_write_input_tokens < 0).then(|| {
            let mut normalized = *other;
            normalized.discard_negative_cache_write();
            normalized
        });
        let other = normalized_other.as_ref().unwrap_or(other);
        macro_rules! add { ($($field:ident),*) => { $(
            if self.$field.checked_add(other.$field).is_none() { self.saturated = true; }
            self.$field = self.$field.saturating_add(other.$field);
        )* }; }
        self.reported_receipts =
            self.reported_receipts
                .zip(other.reported_receipts)
                .map(|(left, right)| {
                    self.saturated |= left.checked_add(right).is_none();
                    left.saturating_add(right)
                });
        self.saturated |= self
            .cache_write_input_tokens
            .checked_add(other.cache_write_input_tokens)
            .is_none();
        self.cache_write_input_tokens = self
            .cache_write_input_tokens
            .saturating_add(other.cache_write_input_tokens);
        add!(
            receipts,
            cache_write_receipts,
            input_tokens,
            cached_input_tokens,
            output_tokens,
            reasoning_output_tokens,
            total_tokens,
            invalid_receipts
        );
        self.saturated |= other.saturated;
    }

    fn difference(&self, before: &Self) -> Option<Self> {
        if self.cache_write_input_tokens < 0 || before.cache_write_input_tokens < 0 {
            return None;
        }
        let reported_receipts = match self.reported_receipts.zip(before.reported_receipts) {
            Some((after, before)) => Some(after.checked_sub(before)?),
            None => None,
        };
        Some(Self {
            receipts: self.receipts.checked_sub(before.receipts)?,
            reported_receipts,
            cache_write_input_tokens: self
                .cache_write_input_tokens
                .checked_sub(before.cache_write_input_tokens)
                .filter(|tokens| *tokens >= 0)?,
            cache_write_receipts: self.cache_write_receipts.checked_sub(before.cache_write_receipts)?,
            input_tokens: self.input_tokens.checked_sub(before.input_tokens)?,
            cached_input_tokens: self.cached_input_tokens.checked_sub(before.cached_input_tokens)?,
            output_tokens: self.output_tokens.checked_sub(before.output_tokens)?,
            reasoning_output_tokens: self
                .reasoning_output_tokens
                .checked_sub(before.reasoning_output_tokens)?,
            total_tokens: self.total_tokens.checked_sub(before.total_tokens)?,
            invalid_receipts: self.invalid_receipts.checked_sub(before.invalid_receipts)?,
            saturated: self.saturated || before.saturated,
        })
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq, JsonSchema, TS)]
pub struct TokenUsageInfo {
    /// Cumulative known consumption, including compaction. Missing receipts are
    /// represented by coverage, not by an assertion that the work was free.
    pub total_token_usage: TokenUsage,
    /// Latest published provider receipt, not a ledger of every provider
    /// request. After a compaction it is that compaction's usage, while
    /// `estimated_context_tokens` keeps the conversation's context size; the
    /// next conversation receipt replaces it. Consumption reconstruction must
    /// use cumulative deltas together with coverage, not sum this field per event.
    pub last_token_usage: TokenUsage,
    /// Local active-context estimate, not observed provider consumption.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number")]
    pub estimated_context_tokens: Option<i64>,
    // TODO(aibrahim): make this not optional
    #[ts(type = "number | null")]
    pub model_context_window: Option<i64>,
}

impl TokenUsageInfo {
    pub fn new_or_append(
        info: &Option<TokenUsageInfo>,
        last: &Option<TokenUsage>,
        model_context_window: Option<i64>,
    ) -> Option<Self> {
        if info.is_none() && last.is_none() {
            return None;
        }

        let mut info = match info {
            Some(info) => info.clone(),
            None => Self {
                total_token_usage: TokenUsage::empty_ledger(),
                last_token_usage: TokenUsage::default(),
                estimated_context_tokens: None,
                model_context_window,
            },
        };
        if let Some(last) = last {
            info.append_last_usage(last);
        }
        info.model_context_window = model_context_window;
        Some(info)
    }

    pub fn append_last_usage(&mut self, last: &TokenUsage) {
        let mut last = last.clone();
        last.discard_negative_counts();
        self.total_token_usage.add_assign(&last);
        self.estimated_context_tokens = if Self::reported_context_tokens(&last).is_some() {
            None
        } else {
            self.context_baseline()
        };
        self.last_token_usage = last;
    }

    /// Publish a receipt that cannot describe the current conversation context.
    pub fn replace_last_usage_preserving_context(&mut self, last: &TokenUsage) {
        self.estimated_context_tokens = self.context_baseline();
        self.last_token_usage = last.clone();
        self.last_token_usage.discard_negative_counts();
    }

    pub fn fill_to_context_window(&mut self, context_window: i64) {
        self.model_context_window = Some(context_window);
        self.estimated_context_tokens = Some(context_window.max(0));
    }

    pub fn context_tokens(&self) -> i64 {
        self.context_baseline().unwrap_or(0)
    }

    fn context_baseline(&self) -> Option<i64> {
        let last = &self.last_token_usage;
        self.estimated_context_tokens
            .or_else(|| Self::reported_context_tokens(last))
            .or_else(|| {
                // Older snapshots lack coverage. Keep their nonempty historical
                // estimate without treating a default zero as observed context.
                (last.coverage.is_none()
                    && last.interval_coverage.is_none()
                    && last.total_tokens > 0)
                    .then_some(last.total_tokens)
            })
    }

    fn reported_context_tokens(last: &TokenUsage) -> Option<i64> {
        if last.coverage.as_ref()?.receipts == 0 {
            return None;
        }
        last.known_total()
    }


    pub fn full_context_window(context_window: i64) -> Self {
        let mut info = Self {
            total_token_usage: TokenUsage::empty_ledger(),
            last_token_usage: TokenUsage::default(),
            estimated_context_tokens: None,
            model_context_window: Some(context_window),
        };
        info.fill_to_context_window(context_window);
        info
    }

    /// A fork inherits context, not the parent's already-consumed provider work.
    pub fn for_fork(&self) -> Self {
        Self {
            total_token_usage: TokenUsage::empty_ledger(),
            last_token_usage: TokenUsage::default(),
            estimated_context_tokens: Some(self.context_tokens()),
            model_context_window: self.model_context_window,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema, TS)]
pub struct TokenCountEvent {
    /// Origin of this observation, not of the cumulative ledger. Older rows,
    /// aggregate snapshots and quota-only updates have no attempt source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub usage_source: Option<String>,
    pub info: Option<TokenUsageInfo>,
    pub rate_limits: Option<RateLimitSnapshot>,
    /// Exact provider receipt for one physical sampling or compaction attempt,
    /// including failed attempts. Aggregates, quota and estimates alone do not
    /// identify an attempt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub sampling_attempt: Option<SamplingAttemptUsageReceipt>,
}

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema, TS)]
pub struct SamplingAttemptUsageReceipt {
    pub sampling_request_id: String,
    pub physical_attempt_id: String,
    pub usage: TokenUsage,
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize, JsonSchema, TS)]
pub struct RateLimitSnapshot {
    pub limit_id: Option<String>,
    pub limit_name: Option<String>,
    pub primary: Option<RateLimitWindow>,
    pub secondary: Option<RateLimitWindow>,
    pub credits: Option<CreditsSnapshot>,
    pub individual_limit: Option<SpendControlLimitSnapshot>,
    /// Backend-reported spend-control state. `None` is unavailable, not a sparse-update recovery.
    pub spend_control_reached: Option<bool>,
    pub plan_type: Option<crate::account::PlanType>,
    pub rate_limit_reached_type: Option<RateLimitReachedType>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, JsonSchema, TS)]
#[serde(rename_all = "snake_case")]
#[ts(rename_all = "snake_case")]
pub enum RateLimitReachedType {
    RateLimitReached,
    WorkspaceOwnerCreditsDepleted,
    WorkspaceMemberCreditsDepleted,
    WorkspaceOwnerUsageLimitReached,
    WorkspaceMemberUsageLimitReached,
}

impl FromStr for RateLimitReachedType {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "rate_limit_reached" => Ok(Self::RateLimitReached),
            "workspace_owner_credits_depleted" => Ok(Self::WorkspaceOwnerCreditsDepleted),
            "workspace_member_credits_depleted" => Ok(Self::WorkspaceMemberCreditsDepleted),
            "workspace_owner_usage_limit_reached" => Ok(Self::WorkspaceOwnerUsageLimitReached),
            "workspace_member_usage_limit_reached" => Ok(Self::WorkspaceMemberUsageLimitReached),
            other => Err(format!("unknown rate limit reached type: {other}")),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize, JsonSchema, TS)]
pub struct RateLimitWindow {
    /// Percentage (0-100) of the window that has been consumed.
    pub used_percent: f64,
    /// Rolling window duration, in minutes.
    #[ts(type = "number | null")]
    pub window_minutes: Option<i64>,
    /// Unix timestamp (seconds since epoch) when the window resets.
    #[ts(type = "number | null")]
    pub resets_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize, JsonSchema, TS)]
pub struct CreditsSnapshot {
    pub has_credits: bool,
    pub unlimited: bool,
    pub balance: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize, JsonSchema, TS)]
pub struct SpendControlLimitSnapshot {
    pub limit: String,
    pub used: String,
    pub remaining_percent: i32,
    pub resets_at: i64,
}

impl TokenUsage {
    /// Normalize malformed absolute counts before publishing a usage snapshot.
    /// Zero replaces an invalid subtotal, not a known measurement of that class.
    pub fn discard_negative_counts(&mut self) {
        let mut coverage = self.coverage.as_mut();
        let mut tracked = self
            .interval_coverage
            .as_deref_mut()
            .map(|interval| &mut interval.tracked);
        let mut invalid = false;
        macro_rules! discard {
            ($($field:ident),* $(,)?) => {$(
                if self.$field < 0 {
                    self.$field = 0;
                    invalid = true;
                    for coverage in coverage.iter_mut().chain(tracked.iter_mut()) {
                        coverage.$field = 0;
                    }
                }
            )*};
        }
        discard!(
            input_tokens,
            cached_input_tokens,
            output_tokens,
            reasoning_output_tokens,
            total_tokens,
        );
        for coverage in coverage.into_iter().chain(tracked) {
            coverage.discard_negative_cache_write();
            if invalid {
                coverage.invalid_receipts = coverage.invalid_receipts.max(1);
            }
        }
    }

    pub fn empty_ledger() -> Self {
        Self {
            coverage: Some(TokenUsageCoverage {
                reported_receipts: Some(0),
                ..Default::default()
            }),
            ..Self::default()
        }
    }

    pub fn missing_receipt() -> Self {
        Self {
            coverage: Some(TokenUsageCoverage {
                receipts: 1,
                reported_receipts: Some(0),
                ..Default::default()
            }),
            ..Self::default()
        }
    }

    pub fn known_input(&self) -> Option<i64> {
        self.known(self.input_tokens, |c| c.input_tokens)
    }
    pub fn known_cached_input(&self) -> Option<i64> {
        self.known(self.cached_input_tokens, |c| c.cached_input_tokens)
    }
    pub fn known_output(&self) -> Option<i64> {
        self.known(self.output_tokens, |c| c.output_tokens)
    }
    pub fn known_reasoning_output(&self) -> Option<i64> {
        self.known(self.reasoning_output_tokens, |c| c.reasoning_output_tokens)
    }
    pub fn known_total(&self) -> Option<i64> {
        if self.coverage.as_ref()?.invalid_receipts != 0 {
            return None;
        }
        self.known(self.total_tokens, |c| c.total_tokens)
    }
    pub fn known_visible_output(&self) -> Option<i64> {
        if self.coverage.as_ref()?.invalid_receipts != 0 {
            return None;
        }
        self.known_output()?
            .checked_sub(self.known_reasoning_output()?)
            .filter(|tokens| *tokens >= 0)
    }
    pub fn known_non_cached_input(&self) -> Option<i64> {
        if self.coverage.as_ref()?.invalid_receipts != 0 {
            return None;
        }
        self.known_input()?
            .checked_sub(self.known_cached_input()?)
            .filter(|tokens| *tokens >= 0)
    }

    pub fn known_cache_write_input(&self) -> Option<i64> {
        let coverage = self.coverage.as_ref()?;
        if coverage.cache_write_receipts == 0 {
            return None;
        }
        self.known(coverage.cache_write_input_tokens, |c| c.cache_write_receipts)
    }


    fn known(&self, value: i64, reported: impl FnOnce(&TokenUsageCoverage) -> u64) -> Option<i64> {
        let coverage = self.coverage.as_ref()?;
        (self.interval_coverage.is_none()
            && !coverage.saturated
            && self.subtotals_have_receipt_backing(coverage, /*has_untracked_additions*/ false)
            && reported(coverage) == coverage.receipts
            && value >= 0)
            .then_some(value)
    }

    /// Subtract snapshots from the same additive ledger, without combining
    /// values across a reset, rollback, or unrelated ledger.
    pub fn difference(&self, before: &Self) -> Self {
        let mut delta = Self {
            input_tokens: self.input_tokens.saturating_sub(before.input_tokens).max(0),
            cached_input_tokens: self
                .cached_input_tokens
                .saturating_sub(before.cached_input_tokens)
                .max(0),
            output_tokens: self
                .output_tokens
                .saturating_sub(before.output_tokens)
                .max(0),
            reasoning_output_tokens: self
                .reasoning_output_tokens
                .saturating_sub(before.reasoning_output_tokens)
                .max(0),
            total_tokens: self.total_tokens.saturating_sub(before.total_tokens).max(0),
            ..Self::default()
        };
        let token_totals = self.token_totals();
        let before_totals = before.token_totals();
        if token_totals
            .into_iter()
            .zip(before_totals)
            .any(|(after, before)| before < 0 || after < before)
        {
            return delta;
        }
        if let Some(after) = self.tracked_coverage() {
            if let Some(before) = before.tracked_coverage() {
                if let Some(untracked_additions) =
                    after.untracked_additions.checked_sub(before.untracked_additions)
                    && let Some(tracked) = after.tracked.difference(&before.tracked)
                {
                    if untracked_additions == 0 {
                        delta.coverage = Some(tracked);
                    } else {
                        delta.interval_coverage = Some(Box::new(TokenUsageIntervalCoverage {
                            untracked_additions,
                            tracked,
                        }));
                    }
                }
            } else if after.untracked_additions == 0
                && before.coverage.is_none()
                && before.interval_coverage.is_none()
                && before_totals == [0; 5]
            {
                // Keep the empty-default baseline compatibility case for
                // all-tracked usage. Without earlier interval bookkeeping,
                // an opaque subtotal cannot otherwise be canceled safely.
                delta.coverage = Some(after.tracked);
            }
        }
        delta
    }

    fn tracked_coverage(&self) -> Option<TokenUsageIntervalCoverage> {
        let interval = self
            .interval_coverage
            .as_deref()
            .copied()
            .or_else(|| self.coverage.map(TokenUsageIntervalCoverage::tracked))?;
        self.subtotals_have_receipt_backing(&interval.tracked, interval.untracked_additions != 0)
            .then_some(interval)
    }

    fn subtotals_have_receipt_backing(
        &self,
        coverage: &TokenUsageCoverage,
        has_untracked_additions: bool,
    ) -> bool {
        // A restored empty ledger may have zero sums, but must not lend
        // measured coverage to a subtotal that no receipt contributed.
        coverage.receipts != 0
            || (coverage.cache_write_input_tokens == 0
                && (has_untracked_additions || self.token_totals() == [0; 5]))
    }

    fn token_totals(&self) -> [i64; 5] {
        [
            self.input_tokens,
            self.cached_input_tokens,
            self.output_tokens,
            self.reasoning_output_tokens,
            self.total_tokens,
        ]
    }

    pub fn is_known_zero(&self) -> bool {
        self.known_total() == Some(0)
    }

    #[deprecated(note = "checks the raw subtotal only; use is_known_zero for accounting")]
    pub fn is_zero(&self) -> bool {
        self.total_tokens == 0
    }

    #[deprecated(note = "returns a raw subtotal; use known_cached_input for accounting")]
    pub fn cached_input(&self) -> i64 {
        self.cached_input_tokens.max(0)
    }

    #[deprecated(note = "subtracts raw subtotals; use known_non_cached_input for accounting")]
    pub fn non_cached_input(&self) -> i64 {
        self.input_tokens
            .saturating_sub(self.cached_input_tokens.max(0))
            .max(0)
    }




    /// In-place nonnegative, saturating element-wise sum, including restored DTOs.
    pub fn add_assign(&mut self, other: &TokenUsage) {
        self.discard_negative_counts();
        // Only malformed operands need an owned copy of their interval bookkeeping.
        let normalized_other = other
            .token_totals()
            .into_iter()
            .any(|count| count < 0)
            .then(|| {
                let mut normalized = other.clone();
                normalized.discard_negative_counts();
                normalized
            });
        let other = normalized_other.as_ref().unwrap_or(other);
        let saturated = self
            .token_totals()
            .into_iter()
            .zip(other.token_totals())
            .any(|(left, right)| left.checked_add(right).is_none());
        let backed_absolute_ledgers = self.interval_coverage.is_none()
            && other.interval_coverage.is_none()
            && self.coverage.as_ref().is_some_and(|coverage| {
                self.subtotals_have_receipt_backing(coverage, /*has_untracked_additions*/ false)
            })
            && other.coverage.as_ref().is_some_and(|coverage| {
                other.subtotals_have_receipt_backing(coverage, /*has_untracked_additions*/ false)
            });
        if backed_absolute_ledgers
            && let (Some(coverage), Some(other_coverage)) =
                (self.coverage.as_mut(), other.coverage.as_ref())
        {
            coverage.add_assign(other_coverage);
            coverage.saturated |= saturated;
        } else {
            let left = self.tracked_coverage();
            let right = other.tracked_coverage();
            // Quarantine unsupported subtotals as opaque additions so later
            // measured receipts cannot turn them into known consumption.
            if left.is_some()
                || right.is_some()
                || self.coverage.is_some()
                || self.interval_coverage.is_some()
                || other.coverage.is_some()
                || other.interval_coverage.is_some()
                || saturated
            {
                let mut left = left.unwrap_or_else(TokenUsageIntervalCoverage::untracked);
                let right = right.unwrap_or_else(TokenUsageIntervalCoverage::untracked);
                left.tracked.add_assign(&right.tracked);
                left.tracked.saturated |= saturated
                    || left.untracked_additions.checked_add(right.untracked_additions).is_none();
                left.untracked_additions = left
                    .untracked_additions
                    .saturating_add(right.untracked_additions);
                self.coverage = None;
                if let Some(saved) = self.interval_coverage.as_deref_mut() {
                    *saved = left;
                } else {
                    self.interval_coverage = Some(Box::new(left));
                }
            }
        }
        self.input_tokens = self.input_tokens.saturating_add(other.input_tokens);
        self.cached_input_tokens = self
            .cached_input_tokens
            .saturating_add(other.cached_input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
        self.reasoning_output_tokens = self
            .reasoning_output_tokens
            .saturating_add(other.reasoning_output_tokens);
        self.total_tokens = self.total_tokens.saturating_add(other.total_tokens);
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, JsonSchema)]
pub struct FinalOutput {
    pub token_usage: TokenUsage,
}

impl From<TokenUsage> for FinalOutput {
    fn from(token_usage: TokenUsage) -> Self {
        Self { token_usage }
    }
}

impl fmt::Display for FinalOutput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let token_usage = &self.token_usage;

        let optional = |value: Option<i64>| {
            value
                .map(format_with_separators)
                .unwrap_or_else(|| "unknown".to_string())
        };
        write!(
            f,
            "Token usage (thread, observed subtotal): total={} input={} cached={} uncached={} output={} reasoning={}",
            format_with_separators(token_usage.total_tokens),
            format_with_separators(token_usage.input_tokens),
            optional(token_usage.known_cached_input()),
            optional(token_usage.known_non_cached_input()),
            format_with_separators(token_usage.output_tokens),
            optional(token_usage.known_reasoning_output()),
        )?;
        match token_usage.coverage.as_ref() {
            Some(coverage) if !coverage.saturated => write!(
                f,
                "; receipts input={}/{} cached={}/{} output={}/{} total={}/{} invalid={}",
                coverage.input_tokens,
                coverage.receipts,
                coverage.cached_input_tokens,
                coverage.receipts,
                coverage.output_tokens,
                coverage.receipts,
                coverage.total_tokens,
                coverage.receipts,
                coverage.invalid_receipts,
            ),
            _ => write!(f, "; metering unknown"),
        }
    }
}
