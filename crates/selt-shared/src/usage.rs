//! Canonical cumulative token and exact nano-USD cost totals shared across
//! `selt-agent`, `selt-runtime`, and `apps/selt`.
//!
//! Stores cost as integer nano-USD (`1 USD = 1_000_000_000`) so wire and UI
//! structs stay `Eq` with zero floating-point drift when merging totals.

use serde::{Deserialize, Serialize};

pub const NANO_USD_PER_USD: u64 = 1_000_000_000;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageTotals {
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub cache_read_tokens: u64,
    #[serde(default)]
    pub cache_write_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub turns: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_nano_usd: Option<u64>,
    #[serde(default)]
    pub cost_partial: bool,
}

impl UsageTotals {
    pub fn is_empty(&self) -> bool {
        self.input_tokens == 0
            && self.cache_read_tokens == 0
            && self.cache_write_tokens == 0
            && self.output_tokens == 0
            && self.turns == 0
            && self.cost_nano_usd.is_none()
    }

    pub fn has_tokens(&self) -> bool {
        self.input_tokens > 0
            || self.output_tokens > 0
            || self.cache_read_tokens > 0
            || self.cache_write_tokens > 0
    }

    pub fn usd_to_nanos(usd: f64) -> Option<u64> {
        if !usd.is_finite() || usd < 0.0 {
            return None;
        }
        let scaled = (usd * (NANO_USD_PER_USD as f64)).round();
        if !scaled.is_finite() || scaled < 0.0 || scaled > (u64::MAX as f64) {
            return None;
        }
        Some(scaled as u64)
    }

    pub fn cost_usd(&self) -> Option<f64> {
        self.cost_nano_usd
            .map(|n| (n as f64) / (NANO_USD_PER_USD as f64))
    }

    pub fn record_turn(
        &mut self,
        input: u64,
        cache_read: u64,
        cache_write: u64,
        output: u64,
        cost_usd: Option<f64>,
    ) {
        self.turns = self.turns.saturating_add(1);
        self.input_tokens = self.input_tokens.saturating_add(input);
        self.cache_read_tokens = self.cache_read_tokens.saturating_add(cache_read);
        self.cache_write_tokens = self.cache_write_tokens.saturating_add(cache_write);
        self.output_tokens = self.output_tokens.saturating_add(output);

        let turn_tokens = input > 0 || cache_read > 0 || cache_write > 0 || output > 0;
        match cost_usd.and_then(Self::usd_to_nanos) {
            Some(nanos) => {
                self.cost_nano_usd = Some(self.cost_nano_usd.unwrap_or(0).saturating_add(nanos));
            }
            None => {
                if turn_tokens {
                    self.cost_partial = true;
                }
            }
        }
    }

    pub fn merge_from(&mut self, other: &UsageTotals) {
        if other.is_empty() {
            return;
        }
        let self_missing_cost = self.has_tokens() && self.cost_nano_usd.is_none();
        let other_missing_cost = other.has_tokens() && other.cost_nano_usd.is_none();

        self.input_tokens = self.input_tokens.saturating_add(other.input_tokens);
        self.cache_read_tokens = self
            .cache_read_tokens
            .saturating_add(other.cache_read_tokens);
        self.cache_write_tokens = self
            .cache_write_tokens
            .saturating_add(other.cache_write_tokens);
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
        self.turns = self.turns.saturating_add(other.turns);

        self.cost_nano_usd = match (self.cost_nano_usd, other.cost_nano_usd) {
            (Some(a), Some(b)) => Some(a.saturating_add(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        self.cost_partial =
            self.cost_partial || other.cost_partial || self_missing_cost || other_missing_cost;
    }

    pub fn format_cost_label(&self) -> Option<String> {
        let nanos = self.cost_nano_usd?;
        if nanos == 0 {
            return None;
        }
        let usd = (nanos as f64) / (NANO_USD_PER_USD as f64);
        let prefix = if self.cost_partial { "~$" } else { "$" };
        let body = if usd < 0.01 {
            format!("{usd:.4}")
        } else if usd < 1.0 {
            format!("{usd:.3}")
        } else {
            format!("{usd:.2}")
        };
        Some(format!("{prefix}{body}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nano_usd_conversion_and_exact_accumulation() {
        assert_eq!(UsageTotals::usd_to_nanos(-0.1), None);
        assert_eq!(UsageTotals::usd_to_nanos(f64::NAN), None);
        assert_eq!(UsageTotals::usd_to_nanos(f64::INFINITY), None);
        assert_eq!(UsageTotals::usd_to_nanos(0.00125), Some(1_250_000));

        let mut a = UsageTotals::default();
        assert!(a.is_empty());
        a.record_turn(1000, 400, 0, 200, Some(0.1));
        a.record_turn(500, 200, 0, 100, Some(0.2));
        // Exact integer math avoids 0.1 + 0.2 == 0.30000000000000004 drift.
        assert_eq!(a.cost_nano_usd, Some(300_000_000));
        assert!(!a.cost_partial);
        assert_eq!(a.turns, 2);
        assert_eq!(a.format_cost_label().as_deref(), Some("$0.300"));
    }

    #[test]
    fn partial_cost_propagates_without_zero_token_taint() {
        let mut parent = UsageTotals::default();
        parent.record_turn(0, 0, 0, 0, None);
        assert!(!parent.cost_partial);

        let mut child_priced = UsageTotals::default();
        child_priced.record_turn(800, 0, 0, 150, Some(0.0042));

        let mut child_unpriced = UsageTotals::default();
        child_unpriced.record_turn(1200, 0, 0, 300, None);
        assert!(child_unpriced.cost_partial);

        parent.merge_from(&child_priced);
        assert!(!parent.cost_partial);
        assert_eq!(parent.format_cost_label().as_deref(), Some("$0.0042"));

        parent.merge_from(&child_unpriced);
        assert!(parent.cost_partial);
        assert_eq!(parent.format_cost_label().as_deref(), Some("~$0.0042"));

        let mut unpriced_first = UsageTotals::default();
        unpriced_first.record_turn(500, 0, 0, 100, None);
        unpriced_first.merge_from(&child_priced);
        assert!(unpriced_first.cost_partial);
        assert_eq!(unpriced_first.cost_nano_usd, Some(4_200_000));
    }

    #[test]
    fn format_cost_label_hides_none_and_zero() {
        assert_eq!(UsageTotals::default().format_cost_label(), None);
        let mut zero = UsageTotals::default();
        zero.record_turn(1000, 0, 0, 50, Some(0.0));
        assert_eq!(zero.format_cost_label(), None);
    }
}
