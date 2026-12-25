//! Owns estimating a prompt's tokens from the last measured prefix.

use std::collections::VecDeque;

/// Ephemeral calibration: resume starts with the local estimator until a fresh
/// completed request supplies a matching provider measurement. The largest of
/// four recent ratios avoids reacting optimistically to one cheap prompt.
#[derive(Clone, Default)]
pub(crate) struct PromptTokenCalibration {
    basis: Option<String>,
    samples: VecDeque<(u64, u64)>,
    covered_prompt: Option<crate::client_common::PromptCalibrationBasis>,
    observed_input_tokens: Option<i64>,
}

impl PromptTokenCalibration {
    pub(crate) fn observe_prompt(
        &mut self,
        model: &str,
        prompt: crate::client_common::PromptCalibrationBasis,
        measured: Option<u64>,
        observed_input: Option<u64>,
    ) {
        if self
            .covered_prompt
            .as_ref()
            .is_none_or(|previous| !prompt.extends(previous))
        {
            self.samples.clear();
        }
        self.observe(
            model,
            measured.map(|measured| (prompt.local_tokens.max(0) as u64, measured)),
        );
        self.observed_input_tokens =
            observed_input.map(|tokens| i64::try_from(tokens).unwrap_or(i64::MAX));
        self.covered_prompt = Some(prompt);
    }

    pub(crate) fn has_measured_prefix(&self, model: &str) -> bool {
        self.basis.as_deref() == Some(model)
            && !self.samples.is_empty()
            && self.covered_prompt.is_some()
    }

    /// The pending planner may replace its scalar estimate only if every
    /// eligible representation has a measured prefix for this model.
    pub(crate) fn estimate_bound_prompt(
        &self,
        model: &str,
        prompt: &crate::client_common::PromptCalibrationBasis,
    ) -> Option<i64> {
        if !self.has_measured_prefix(model) {
            return None;
        }
        self.estimate_extension(model, prompt)
    }

    pub(crate) fn estimate_prompt(
        &self,
        model: &str,
        prompt: &crate::client_common::PromptCalibrationBasis,
    ) -> i64 {
        self.estimate_extension(model, prompt).unwrap_or(prompt.local_tokens)
    }

    fn estimate_extension(
        &self,
        model: &str,
        prompt: &crate::client_common::PromptCalibrationBasis,
    ) -> Option<i64> {
        let previous = self.covered_prompt.as_ref().filter(|previous| prompt.extends(previous))?;
        // Only the observed prefix is calibrated. Newly appended content has
        // independent cost, and changed schemas/projections cannot reuse it.
        let observed = self
            .basis
            .as_deref()
            .filter(|basis| *basis == model)
            .and(self.observed_input_tokens)
            .unwrap_or(0);
        Some(self.estimate_ratio(model, previous.local_tokens)
            .max(observed)
            .saturating_add(
                prompt
                    .local_tokens
                    .saturating_sub(previous.local_tokens)
                    .max(0),
            ))
    }

    pub(crate) fn observe(&mut self, model: &str, sample: Option<(u64, u64)>) {
        if self.basis.as_deref() != Some(model) {
            self.samples.clear();
            self.covered_prompt = None;
            self.observed_input_tokens = None;
            self.basis = Some(model.to_owned());
        }
        let Some((local, measured)) = sample.filter(|(local, measured)| {
            *local > 0 && *local <= i64::MAX as u64 && *measured > 0 && *measured <= i64::MAX as u64
        }) else {
            self.samples.clear();
            return;
        };
        self.samples.push_back((local, measured));
        if self.samples.len() > 4 {
            self.samples.pop_front();
        }
    }

    pub(crate) fn estimate(&self, model: &str, local: i64) -> i64 {
        // A bare scalar has no representation identity. Only prepared prompts
        // can reuse production calibration, including downward calibration.
        if self.covered_prompt.is_some() {
            return local;
        }
        self.estimate_ratio(model, local)
    }

    fn estimate_ratio(&self, model: &str, local: i64) -> i64 {
        if self.basis.as_deref() != Some(model) {
            return local;
        }
        let Some(&(denominator, numerator)) = self.samples.iter().max_by(|(al, ap), (bl, bp)| {
            (u128::from(*ap) * u128::from(*bl)).cmp(&(u128::from(*bp) * u128::from(*al)))
        }) else {
            return local;
        };
        let adjusted =
            (local.max(0) as u128 * u128::from(numerator)).div_ceil(u128::from(denominator));
        i64::try_from(adjusted).unwrap_or(i64::MAX)
    }
}
