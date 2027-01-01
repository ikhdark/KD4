//! Owns what trims and summaries cost, and which is the cheaper way to make room.
//!
//! Prices are in uncached input tokens. A relief is worth what its window costs
//! per request: the one-time cost spread over the requests its room lasts for,
//! plus the cached prompt that each of them sends again.

/// Output tokens cost five times an uncached input token.
const OUTPUT_PRICE: f64 = 5.0;
/// Recorded sessions grow by about this much per request near the limit.
const DEFAULT_GROWTH_PER_REQUEST: i64 = 2_700;
/// Text to read again after a summary, and the requests that takes. The
/// recorded summaries saw 13,000 to 33,000 tokens return. A summary loses
/// detail that a trim keeps recoverable, so it is charged above that.
const SUMMARY_REREAD_TOKENS: f64 = 40_000.0;
const SUMMARY_REREAD_REQUESTS: f64 = 5.0;
const REREAD_REQUEST_OUTPUT_TOKENS: f64 = 500.0;
const SUMMARY_OUTPUT_TOKENS: f64 = 5_000.0;
/// How many times an early trim is charged for the text that it is expected to see
/// again. Replayed over 912 recorded threads, twice kept the saving where little
/// returns and the loss small where much does. A limit forces no early trim, so
/// waiting is always open to it.
const EARLY_RETURN_CHARGE: f64 = 2.0;
/// Share of the limit that a summary leaves filled when this session has not
/// had one yet. The recorded ones left 28 to 37 percent.
const DEFAULT_SUMMARY_SHARE: f64 = 1.0 / 3.0;

/// The window as it stands when it needs room.
#[derive(Clone, Copy, Debug)]
pub(super) struct FullWindow {
    pub(super) total_tokens: i64,
    /// The part of the total that counts against the limit.
    pub(super) scope_tokens: i64,
    pub(super) scope_limit: i64,
    /// Estimated reuse of the first request's cached prefix after a rewrite.
    pub(super) fixed_tokens: i64,
    /// Prompt after this session's previous summary, if this window follows one.
    pub(super) after_summary_tokens: Option<i64>,
    /// Measured since the last relief, when there is enough to measure.
    pub(super) growth_per_request: Option<i64>,
    /// Price of a cached input token relative to an uncached one.
    pub(super) cached_price: f64,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct TrimForecast {
    pub(super) saved_tokens: i64,
    /// Input the next request is expected to send uncached.
    pub(super) uncached_tokens: i64,
    /// Share of its text that is expected to be shown again.
    pub(super) returned_share: f64,
}

/// A trim before the limit, which the cost of keeping its outputs has to cover.
#[derive(Clone, Copy, Debug)]
pub(super) struct EarlyTrim {
    pub(super) saved_tokens: f64,
    /// History that the next request sends uncached.
    pub(super) rewritten_tokens: f64,
    /// The whole prompt after the trim.
    pub(super) prompt_tokens: f64,
    pub(super) returned_share: f64,
    pub(super) cached_price: f64,
}

impl EarlyTrim {
    /// In uncached input tokens, like the other prices.
    pub(super) fn cost(&self) -> f64 {
        let returned = self.saved_tokens * self.returned_share.clamp(0.0, 1.0);
        let reread_requests = returned * SUMMARY_REREAD_REQUESTS / SUMMARY_REREAD_TOKENS;
        let reread = returned
            + reread_requests
                * (self.cached_price * self.prompt_tokens + OUTPUT_PRICE * REREAD_REQUEST_OUTPUT_TOKENS);
        self.rewritten_tokens * (1.0 - self.cached_price) + EARLY_RETURN_CHARGE * reread
    }
}

/// Expected miss after fixed prefix credit, both at planning and at admission.
pub(super) fn expected_miss(body: f64, shared: f64, credit: f64) -> i64 {
    (body - shared.min(body) * credit) as i64
}

/// What stands against a trim.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum SummaryProspect {
    Possible {
        /// It is being written already, so its request is paid for.
        started: bool,
    },
    /// The provider could not write one, or a worker would hand its task back with
    /// nothing to show. Any trim that fits is better than that.
    Impossible,
}

#[derive(Clone, Copy, Debug, serde::Serialize)]
pub(super) struct WindowPrice {
    pub(super) requests: f64,
    pub(super) per_request: f64,
}

#[derive(Clone, Copy, Debug, serde::Serialize)]
pub(super) struct ReliefPrices {
    pub(super) trim: WindowPrice,
    pub(super) summary: Option<WindowPrice>,
    pub(super) trim_is_worth_it: bool,
}

impl FullWindow {
    fn growth(&self) -> f64 {
        self.growth_per_request.unwrap_or(DEFAULT_GROWTH_PER_REQUEST).max(1) as f64
    }

    /// Input that the limit does not count. After a summary that includes the summary.
    fn uncounted_tokens(&self) -> i64 {
        self.total_tokens.saturating_sub(self.scope_tokens).max(0)
    }

    /// What a prompt of this size sends uncached once its history was rewritten.
    pub(super) fn rewritten_tokens(&self, prompt: i64) -> i64 {
        prompt.saturating_sub(self.fixed_tokens).max(0)
    }

    /// A window that starts at `start` tokens within the scope.
    fn price(&self, start: f64, one_time: f64) -> WindowPrice {
        let limit = self.scope_limit as f64;
        let requests = ((limit - start) / self.growth()).max(1.0);
        let average = self.uncounted_tokens() as f64 + (start + limit.max(start)) / 2.0;
        WindowPrice {
            requests,
            per_request: one_time / requests + self.cached_price * average,
        }
    }

    pub(super) fn trim_price(&self, trim: &TrimForecast) -> WindowPrice {
        let saved = trim.saved_tokens as f64;
        let returned = saved * trim.returned_share.clamp(0.0, 1.0);
        let start = self.scope_tokens as f64 - saved + returned;
        self.price(start, trim.uncached_tokens as f64 * (1.0 - self.cached_price) + returned)
    }

    fn summary_price(&self, started: bool) -> WindowPrice {
        let summary = self.after_summary_tokens.unwrap_or_else(|| {
            self.uncounted_tokens().saturating_add((self.scope_limit as f64 * DEFAULT_SUMMARY_SHARE) as i64)
        });
        let prompt = summary as f64;
        let body = summary.saturating_sub(self.uncounted_tokens()).max(0) as f64;
        let reread_requests = SUMMARY_REREAD_REQUESTS
            * (self.cached_price * (prompt + SUMMARY_REREAD_TOKENS)
                + OUTPUT_PRICE * REREAD_REQUEST_OUTPUT_TOKENS);
        let writing = if started {
            0.0
        } else {
            self.cached_price * self.total_tokens as f64 + OUTPUT_PRICE * SUMMARY_OUTPUT_TOKENS
        };
        self.price(
            body + SUMMARY_REREAD_TOKENS,
            self.rewritten_tokens(summary) as f64 * (1.0 - self.cached_price)
                + SUMMARY_REREAD_TOKENS + reread_requests + writing,
        )
    }

    pub(super) fn compare(&self, trim: &TrimForecast, prospect: SummaryProspect) -> ReliefPrices {
        let trim = self.trim_price(trim);
        let summary = match prospect {
            SummaryProspect::Possible { started } => Some(self.summary_price(started)),
            SummaryProspect::Impossible => None,
        };
        let trim_is_worth_it = summary.is_none_or(|summary| trim.per_request <= summary.per_request);
        ReliefPrices { trim, summary, trim_is_worth_it }
    }
}
