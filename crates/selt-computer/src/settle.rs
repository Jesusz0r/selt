//! Two-phase Causal Settle state machine for Web and Desktop surfaces.
//!
//! Pure deterministic state machine (explicit `now_ms: u64`, zero OS clock or UI deps):
//! - **Phase 1 (Input-Ack):** waits briefly (`ack_window_ms`) for the surface to acknowledge
//!   an action (signal paint, load transition, network start, or DOM mutation).
//! - **Phase 2 (Causal Quiescence):** waits until `quiet_ms` elapses after the last non-noise
//!   signal activity with `!loading && in_flight_requests == 0`.
//! - **Animation cap:** prevents continuous unmasked paint-only loops from burning the full
//!   `max_ms` budget when network & main-frame load are idle (`animation_cap_ms`).
//! - **Slow navigation extension:** automatically extends `max_ms` up to `navigation_max_ms`
//!   (clamped to caller budget) when `loading == true` (e.g. 1.8s+ SSR TTFB).

use crate::protocol::{
    DEFAULT_SETTLE_ANIMATION_CAP_MS, DEFAULT_SETTLE_MAX_MS, DEFAULT_SETTLE_NAVIGATION_MAX_MS,
    DEFAULT_SETTLE_QUIET_MS,
};

/// Tuning parameters for a single settle run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CausalSettleConfig {
    /// Minimum initial grace period waiting for input acknowledgement (ms).
    pub ack_window_ms: u64,
    /// Quiet period after last non-noise activity before declaring settled (ms).
    pub quiet_ms: u64,
    /// Default settle cap for normal in-page updates (ms).
    pub max_ms: u64,
    /// Cap when only repeated paints occur with no active network/loading (ms).
    pub animation_cap_ms: u64,
    /// Extended cap when `loading == true` (real navigation / slow SSR) (ms).
    pub navigation_max_ms: u64,
}

impl Default for CausalSettleConfig {
    fn default() -> Self {
        Self {
            ack_window_ms: 40,
            quiet_ms: DEFAULT_SETTLE_QUIET_MS,
            max_ms: DEFAULT_SETTLE_MAX_MS,
            animation_cap_ms: DEFAULT_SETTLE_ANIMATION_CAP_MS,
            navigation_max_ms: DEFAULT_SETTLE_NAVIGATION_MAX_MS,
        }
    }
}

/// Snapshot of live surface signals passed on every settle tick.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SettleSignals {
    pub now_ms: u64,
    pub loading: bool,
    pub in_flight_requests: usize,
    /// Monotonic counter incremented ONLY on non-noise visual changes (`TileGrid::signal_paint_seq`).
    pub signal_paint_seq: u64,
    /// Monotonic counter incremented on every frame paint (including masked noise).
    pub raw_paint_seq: u64,
    /// Monotonic counter incremented on network request starts.
    pub net_seq: u64,
    /// `true` if a URL change/navigation was observed since step start.
    pub navigated: bool,
    /// `true` if a JS dialog or popup opened since step start.
    pub dialog_or_popup: bool,
}

/// Why the settle machine finished.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettleReason {
    /// Surface went quiet after activity (or no activity after ack window).
    Quiet,
    /// Stopped early because a dialog or popup interrupted flow.
    Interrupted,
    /// Capped continuous paint-only animation while load and network were idle.
    AnimationCapped,
    /// Reached `max_ms` / `navigation_max_ms` or hard budget deadline.
    DeadlineReached,
}

/// Final causal summary when settle finishes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SettleReport {
    pub elapsed_ms: u64,
    pub reason: SettleReason,
    /// `true` if any causal effect (signal paint, network start, navigation, or dialog/popup) occurred.
    pub causal_effect: bool,
    /// `true` if a navigation/load was observed during settle.
    pub saw_navigation: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettleDecision {
    Pending { next_poll_ms: u64 },
    Settled(SettleReport),
}

/// Stateful causal settle tracker for one step or trailing batch settle.
#[derive(Clone, Copy, Debug)]
pub struct CausalSettleMachine {
    config: CausalSettleConfig,
    started_ms: u64,
    hard_budget_ms: u64,
    base_signal_paint_seq: u64,
    last_signal_paint_seq: u64,
    base_net_seq: u64,
    last_activity_ms: u64,
    first_paint_only_ms: Option<u64>,
    saw_loading: bool,
    saw_causal_effect: bool,
    saw_navigation: bool,
}

impl CausalSettleMachine {
    pub fn new(
        config: CausalSettleConfig,
        started_ms: u64,
        hard_budget_ms: u64,
        base_signal_paint_seq: u64,
        base_net_seq: u64,
    ) -> Self {
        Self {
            config,
            started_ms,
            hard_budget_ms,
            base_signal_paint_seq,
            last_signal_paint_seq: base_signal_paint_seq,
            base_net_seq,
            last_activity_ms: started_ms,
            first_paint_only_ms: None,
            saw_loading: false,
            saw_causal_effect: false,
            saw_navigation: false,
        }
    }

    pub fn tick(&mut self, signals: SettleSignals) -> SettleDecision {
        let now = signals.now_ms.max(self.started_ms);
        let elapsed = now.saturating_sub(self.started_ms);

        if signals.navigated && !self.saw_navigation {
            self.saw_navigation = true;
            self.saw_causal_effect = true;
            self.last_activity_ms = now;
        }
        if signals.loading {
            self.saw_loading = true;
            self.saw_causal_effect = true;
            self.last_activity_ms = now;
            self.first_paint_only_ms = None;
        }
        if signals.net_seq > self.base_net_seq || signals.in_flight_requests > 0 {
            self.saw_causal_effect = true;
            if signals.in_flight_requests > 0 {
                self.last_activity_ms = now;
                self.first_paint_only_ms = None;
            }
        }
        if signals.signal_paint_seq > self.last_signal_paint_seq {
            self.last_signal_paint_seq = signals.signal_paint_seq;
            self.saw_causal_effect = true;
            self.last_activity_ms = now;
            if !signals.loading && signals.in_flight_requests == 0 {
                self.first_paint_only_ms.get_or_insert(now);
            }
        } else if signals.signal_paint_seq > self.base_signal_paint_seq {
            self.saw_causal_effect = true;
        }

        if signals.dialog_or_popup {
            self.saw_causal_effect = true;
            return SettleDecision::Settled(SettleReport {
                elapsed_ms: elapsed,
                reason: SettleReason::Interrupted,
                causal_effect: true,
                saw_navigation: self.saw_navigation,
            });
        }

        // Compute effective deadline: extend to navigation_max_ms whenever a real main-frame
        // navigation load was observed so post-load paint/hydration is never cut off at 1500ms.
        let effective_max = if signals.loading || self.saw_loading {
            self.config.navigation_max_ms.max(self.config.max_ms)
        } else {
            self.config.max_ms
        };
        let deadline_ms = self
            .started_ms
            .saturating_add(effective_max)
            .min(self.hard_budget_ms);

        if now >= deadline_ms {
            return SettleDecision::Settled(SettleReport {
                elapsed_ms: elapsed,
                reason: SettleReason::DeadlineReached,
                causal_effect: self.saw_causal_effect,
                saw_navigation: self.saw_navigation,
            });
        }

        let idle_net_and_load = !signals.loading && signals.in_flight_requests == 0;

        // Animation cap: if only unmasked paints keep firing with no active load/network,
        // settle promptly instead of burning the full 1500ms cap.
        if idle_net_and_load
            && let Some(first_anim) = self.first_paint_only_ms
            && now.saturating_sub(first_anim) >= self.config.animation_cap_ms
        {
            return SettleDecision::Settled(SettleReport {
                elapsed_ms: elapsed,
                reason: SettleReason::AnimationCapped,
                causal_effect: self.saw_causal_effect,
                saw_navigation: self.saw_navigation,
            });
        }

        // Phase 1: hold briefly until ack_window_ms unless we already saw activity.
        if !self.saw_causal_effect && elapsed < self.config.ack_window_ms {
            let wait = self.config.ack_window_ms.saturating_sub(elapsed).min(20);
            return SettleDecision::Pending {
                next_poll_ms: wait.max(5),
            };
        }

        // Phase 2: settle once quiet_ms has elapsed since last non-noise activity.
        let quiet_elapsed = now.saturating_sub(self.last_activity_ms);
        if idle_net_and_load && quiet_elapsed >= self.config.quiet_ms {
            return SettleDecision::Settled(SettleReport {
                elapsed_ms: elapsed,
                reason: SettleReason::Quiet,
                causal_effect: self.saw_causal_effect,
                saw_navigation: self.saw_navigation,
            });
        }

        let next_poll = if idle_net_and_load {
            self.config
                .quiet_ms
                .saturating_sub(quiet_elapsed)
                .clamp(5, 25)
        } else {
            25
        };
        SettleDecision::Pending {
            next_poll_ms: next_poll,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settles_fast_when_60fps_spinner_is_noise_masked() {
        let mut m = CausalSettleMachine::new(CausalSettleConfig::default(), 1000, 21_000, 10, 5);
        // Click produces one signal paint at t=1016, then spinner keeps bumping raw_paint_seq only.
        assert!(matches!(
            m.tick(SettleSignals {
                now_ms: 1016,
                signal_paint_seq: 11,
                raw_paint_seq: 11,
                net_seq: 5,
                ..Default::default()
            }),
            SettleDecision::Pending { .. }
        ));
        for step in 1..=6u64 {
            let dec = m.tick(SettleSignals {
                now_ms: 1016 + step * 20,
                signal_paint_seq: 11,
                raw_paint_seq: 11 + step,
                net_seq: 5,
                ..Default::default()
            });
            if step >= 5 {
                match dec {
                    SettleDecision::Settled(rep) => {
                        assert_eq!(rep.reason, SettleReason::Quiet);
                        assert!(rep.causal_effect);
                        assert!(rep.elapsed_ms <= 130);
                        return;
                    }
                    SettleDecision::Pending { .. } => {}
                }
            }
        }
        panic!("should have settled quickly despite raw_paint_seq spinner ticks");
    }

    #[test]
    fn extends_deadline_for_slow_1800ms_ssr_navigation() {
        let mut m = CausalSettleMachine::new(CausalSettleConfig::default(), 0, 20_000, 0, 0);
        // Main frame starts loading at t=20 and finishes at t=1850 (past default 1500ms!).
        for t in (20..=1800).step_by(200) {
            let dec = m.tick(SettleSignals {
                now_ms: t,
                loading: true,
                in_flight_requests: 1,
                net_seq: 1,
                ..Default::default()
            });
            assert!(
                matches!(dec, SettleDecision::Pending { .. }),
                "must not cut off slow navigation at t={t}"
            );
        }
        // Navigation completes at t=1850 and paints once.
        assert!(matches!(
            m.tick(SettleSignals {
                now_ms: 1850,
                loading: false,
                in_flight_requests: 0,
                signal_paint_seq: 1,
                net_seq: 1,
                navigated: true,
                ..Default::default()
            }),
            SettleDecision::Pending { .. }
        ));
        match m.tick(SettleSignals {
            now_ms: 1960,
            loading: false,
            in_flight_requests: 0,
            signal_paint_seq: 1,
            net_seq: 1,
            navigated: true,
            ..Default::default()
        }) {
            SettleDecision::Settled(rep) => {
                assert_eq!(rep.reason, SettleReason::Quiet);
                assert!(rep.saw_navigation);
                assert!(rep.causal_effect);
            }
            other => panic!("expected settled after slow nav completed, got {other:?}"),
        }
    }

    #[test]
    fn animation_cap_prevents_1500ms_stall_on_unmasked_css_loop() {
        let mut m = CausalSettleMachine::new(CausalSettleConfig::default(), 0, 20_000, 0, 0);
        for i in 1..=25u64 {
            let dec = m.tick(SettleSignals {
                now_ms: i * 20,
                signal_paint_seq: i,
                raw_paint_seq: i,
                ..Default::default()
            });
            if let SettleDecision::Settled(rep) = dec {
                assert_eq!(rep.reason, SettleReason::AnimationCapped);
                assert!(rep.elapsed_ms <= 360);
                return;
            }
        }
        panic!("expected AnimationCapped settle well before 1500ms");
    }
}
