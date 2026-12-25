//! Tracks the account credit balance across one turn.

use super::super::TurnTimingState;

#[derive(Clone, Copy, Debug, Default)]
pub(in crate::turn_timing) enum CreditBalanceWindow {
    #[default]
    Unbound,
    Account {
        start: Option<f64>,
        end: Option<f64>,
    },
    Incomparable,
}

fn observed_credit_balance(
    credits: Option<&codex_protocol::protocol::CreditsSnapshot>,
) -> Option<f64> {
    credits
        .filter(|credits| !credits.unlimited)?
        .balance
        .as_deref()?
        .parse::<f64>()
        .ok()
        .filter(|value| value.is_finite() && *value >= 0.0)
}

/// Balances arrive as decimal strings but are held as `f64`; a raw difference
/// prints binary noise ("0.20000000000000107"). Nine decimals keep any real
/// credit amount and drop that noise.
pub(in crate::turn_timing) fn credit_delta_text(delta: f64) -> String {
    let text = format!("{delta:.9}");
    let text = text.trim_end_matches('0').trim_end_matches('.');
    if text.is_empty() || text == "-0" {
        "0".to_string()
    } else {
        text.to_string()
    }
}

impl TurnTimingState {
    pub fn bind_credit_balance_scope(
        &self,
        account_known: bool,
        account_changed: bool,
        baseline: Option<&codex_protocol::protocol::CreditsSnapshot>,
    ) {
        let mut state = self.state();
        if state.completed_snapshot.is_some() {
            return;
        }
        match state.credit_balance {
            CreditBalanceWindow::Unbound if account_known => {
                state.credit_balance = CreditBalanceWindow::Account {
                    start: observed_credit_balance(baseline),
                    end: None,
                };
            }
            CreditBalanceWindow::Account { .. } if !account_known || account_changed => {
                state.credit_balance = CreditBalanceWindow::Incomparable;
            }
            _ => {}
        }
    }

    pub fn observe_credits(&self, credits: Option<&codex_protocol::protocol::CreditsSnapshot>) {
        let Some(balance) = observed_credit_balance(credits) else {
            return;
        };
        let mut state = self.state();
        if state.completed_snapshot.is_none()
            && let CreditBalanceWindow::Account { start, end } = &mut state.credit_balance
        {
            if start.is_none() {
                *start = Some(balance);
            } else {
                *end = Some(balance);
            }
        }
    }
}
