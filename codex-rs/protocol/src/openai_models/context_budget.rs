//! Derives usable context and compaction limits from a model row.

use super::ModelInfo;

impl ModelInfo {
    pub fn resolved_context_window(&self) -> Option<i64> {
        self.context_window.or(self.max_context_window)
    }

    /// Input capacity after reserving the configured headroom.
    pub fn effective_context_window(&self) -> Option<i64> {
        self.resolved_context_window().map(|window| {
            let percent = self.effective_context_window_percent;
            if (1..=100).contains(&percent) {
                // The scaled result fits in i64, but the intermediate product may not.
                ((i128::from(window) * i128::from(percent)) / 100) as i64
            } else {
                // Preserve the legacy result for callers that bypass capability validation.
                window.saturating_mul(percent) / 100
            }
        })
    }

    /// Model-derived ceiling before applying the optional per-model override.
    pub fn default_auto_compact_token_limit(&self) -> Option<i64> {
        self
            .resolved_context_window()
            .zip(self.effective_context_window())
            .map(|(context_window, effective_window)| {
                let default_limit = ((i128::from(context_window) * 9) / 10) as i64;
                default_limit.min(effective_window)
            })
    }

    pub fn auto_compact_token_limit(&self) -> Option<i64> {
        let context_limit = self.default_auto_compact_token_limit();
        let config_limit = self.auto_compact_token_limit;
        if let Some(context_limit) = context_limit {
            return Some(
                config_limit.map_or(context_limit, |limit| std::cmp::min(limit, context_limit)),
            );
        }
        config_limit
    }

    /// In body-after-prefix mode the carried input is not billable growth,
    /// but it still occupies the physical window. Keep the model's normal
    /// fraction of usable headroom in the remaining space. A lower configured
    /// body limit is absolute, not a percentage and not charged for the prefix.
    pub fn auto_compact_body_limit(&self, prefill: Option<i64>) -> Option<i64> {
        let limit = self.auto_compact_token_limit()?;
        let (Some(prefix), Some(window), Some(ceiling)) = (
            prefill.filter(|n| *n > 0),
            self.effective_context_window().filter(|n| *n > 0),
            self.default_auto_compact_token_limit(),
        ) else {
            return Some(limit);
        };
        let remaining = window.saturating_sub(prefix).max(0);
        let body = i128::from(remaining) * i128::from(ceiling) / i128::from(window);
        // Zero growth never trips a soft limit just because the prefix is
        // large. The independent physical check still covers the whole input.
        Some(limit.min((body as i64).max(1)))
    }
}
