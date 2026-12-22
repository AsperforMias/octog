// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Deterministic Phase 20 quiet-gate evaluation (RFC 0246 sections 1-3).

use serde_json::json;

use crate::contracts::notices::{
    DeferReason, GateDecision, InboxReason, NoticeError, TopicId, TopicState, Urgency,
};
use crate::kernel::json_digest::canonical_sha256;

/// RFC 0246 defaults, all overridable through fail-closed configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NotificationPolicyConfig {
    /// Increment for a normal signal.
    pub normal_delta: u32,
    /// Increment for an urgent signal.
    pub urgent_delta: u32,
    /// PriorityScore subtracted for every prior user ignore.
    pub dismiss_penalty: u32,
    /// Minimum effective increment after penalties.
    pub min_delta: u32,
    /// Lowest accumulated priority_score that produces a notice (`>=` passes).
    pub threshold: u32,
    /// Non-urgent topic cooldown in milliseconds.
    pub cooldown_millis: u64,
    /// Maximum normal notices delivered in one local day.
    pub daily_quota: u64,
    /// Hard cap for accumulated priority_score.
    pub priority_cap: u32,
    /// Fixed-offset quiet-hours policy.
    pub quiet_hours: QuietHours,
}

impl Default for NotificationPolicyConfig {
    fn default() -> Self {
        Self {
            normal_delta: 35,
            urgent_delta: 100,
            dismiss_penalty: 15,
            min_delta: 5,
            threshold: 75,
            cooldown_millis: 12 * 60 * 60 * 1000,
            daily_quota: 5,
            priority_cap: 1_000_000,
            quiet_hours: QuietHours::default(),
        }
    }
}

impl NotificationPolicyConfig {
    /// Rejects every invalid value before a caller can start watchers or dispatchers.
    pub fn validate(&self) -> Result<(), crate::contracts::notices::NoticeError> {
        use crate::contracts::notices::NoticeError;

        if self.min_delta == 0
            || self.min_delta > self.normal_delta
            || self.min_delta > self.urgent_delta
        {
            return Err(NoticeError::InvalidValue {
                field: "min_delta",
                reason: "must be positive and no greater than either delta",
            });
        }
        if self.normal_delta == 0 || self.urgent_delta == 0 || self.dismiss_penalty == 0 {
            return Err(NoticeError::InvalidValue {
                field: "delta",
                reason: "must be positive",
            });
        }
        if self.threshold == 0 || self.priority_cap < self.urgent_delta {
            return Err(NoticeError::InvalidValue {
                field: "threshold",
                reason: "must be positive and priority_cap must cover urgent_delta",
            });
        }
        if self.cooldown_millis == 0
            || self.cooldown_millis > i64::MAX as u64
            || self.daily_quota == 0
        {
            return Err(NoticeError::InvalidValue {
                field: "quota",
                reason: "cooldown and daily quota must be positive",
            });
        }
        if self.quiet_hours.start_minute >= 24 * 60
            || self.quiet_hours.end_minute >= 24 * 60
            || !(-14 * 60..=14 * 60).contains(&self.quiet_hours.utc_offset_minutes)
        {
            return Err(NoticeError::InvalidValue {
                field: "quiet_hours",
                reason: "minutes must be valid and offset within 14 hours",
            });
        }
        Ok(())
    }
}

/// Quiet-hours interval and the fixed UTC offset used for all local-day arithmetic.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QuietHours {
    /// Inclusive local start minute of day.
    pub start_minute: u32,
    /// Exclusive local end minute of day.
    pub end_minute: u32,
    /// Offset from UTC in minutes (`-840..=840`).
    pub utc_offset_minutes: i32,
}

impl Default for QuietHours {
    fn default() -> Self {
        Self {
            start_minute: 22 * 60 + 30,
            end_minute: 7 * 60 + 30,
            utc_offset_minutes: 8 * 60,
        }
    }
}

/// Returns the effective increment, or `None` when any required calculation would overflow.
pub fn effective_delta(delta: u32, dismiss_count: u32, floor: u32) -> Option<u32> {
    effective_delta_with_penalty(delta, dismiss_count, floor, 15)
}

fn effective_delta_with_penalty(
    delta: u32,
    dismiss_count: u32,
    floor: u32,
    dismiss_penalty: u32,
) -> Option<u32> {
    delta
        .checked_sub(dismiss_count.checked_mul(dismiss_penalty)?)
        .filter(|remaining| *remaining >= floor)
        .or(if floor == 0 { None } else { Some(floor) })
}

/// Adds an effective increment to a topic without wrapping or silently saturating.
pub fn accumulate(
    state: &TopicState,
    delta: u32,
    config: &NotificationPolicyConfig,
) -> Result<TopicState, NoticeError> {
    let increment = effective_delta_with_penalty(
        delta,
        state.dismiss_count,
        config.min_delta,
        config.dismiss_penalty,
    )
    .ok_or(NoticeError::TooLarge)?;
    let priority_score = state
        .priority_score
        .checked_add(increment)
        .filter(|total| *total <= config.priority_cap)
        .ok_or(NoticeError::TooLarge)?;
    Ok(TopicState {
        priority_score,
        dismiss_count: state.dismiss_count,
        last_notice_at_millis: state.last_notice_at_millis,
    })
}

/// Directory signals use the parent of their key; Feed sources always use one feed-level topic.
pub fn topic_id(source_id: &str, topic_path: &str) -> TopicId {
    TopicId::new(source_id, topic_path)
}

/// Returns the directory parent path with `/` separators; the root maps to the empty string.
pub fn directory_topic_path(key: &str) -> &str {
    let Some((parent, _)) = key.rsplit_once('/') else {
        return "";
    };
    parent
}

/// Computes the RFC 0246 deduplication identity with canonical JSON and SHA-256.
pub fn dedupe_key(source_id: &str, key: &str, content_digest: &[u8; 32]) -> String {
    let hex_digest = content_digest
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    canonical_sha256(&json!({
        "content_digest": hex_digest,
        "key": key,
        "source_id": source_id,
    }))
}

/// Evaluates gates in the exact RFC order: dedupe, cooldown, threshold, quiet hours, quota.
pub fn evaluate(
    state: &TopicState,
    duplicate: bool,
    urgency: Urgency,
    now_millis: i64,
    local_dispatched_count: u64,
    channel_configured: bool,
    config: &NotificationPolicyConfig,
) -> GateDecision {
    if duplicate {
        return GateDecision::Duplicate;
    }
    if urgency != Urgency::Urgent {
        let within_cooldown = state
            .last_notice_at_millis
            .is_some_and(|last| cooldown_remaining(last, now_millis, config.cooldown_millis) > 0);
        if within_cooldown {
            return GateDecision::Inbox {
                reason: InboxReason::Cooldown,
            };
        }
        if state.priority_score < config.threshold {
            return GateDecision::Inbox {
                reason: InboxReason::BelowThreshold,
            };
        }
        let local_minute = local_minute_of_day(now_millis, config.quiet_hours.utc_offset_minutes);
        if is_in_quiet_hours(local_minute, config.quiet_hours) {
            return GateDecision::Deferred {
                reason: DeferReason::QuietHours,
                deliver_after_millis: quiet_hours_end_after(
                    now_millis,
                    config.quiet_hours.utc_offset_minutes,
                    config.quiet_hours,
                ),
            };
        }
        if local_dispatched_count >= config.daily_quota {
            return GateDecision::Deferred {
                reason: DeferReason::DailyQuota,
                deliver_after_millis: next_local_day_start_after(
                    now_millis,
                    config.quiet_hours.utc_offset_minutes,
                    config.quiet_hours,
                ),
            };
        }
    }
    if !channel_configured {
        return GateDecision::Inbox {
            reason: InboxReason::NoChannel,
        };
    }
    GateDecision::Notice
}

/// Topic state after a threshold pass: priority_score is consumed and the cooldown clock starts.
pub fn state_after_notice(state: &TopicState, now_millis: i64) -> TopicState {
    TopicState {
        priority_score: 0,
        dismiss_count: state.dismiss_count,
        last_notice_at_millis: Some(now_millis),
    }
}

/// Returns milliseconds remaining in cooldown, clamped to zero at the exact boundary.
pub fn cooldown_remaining(
    last_notice_at_millis: i64,
    now_millis: i64,
    cooldown_millis: u64,
) -> i64 {
    let elapsed = now_millis.saturating_sub(last_notice_at_millis).max(0) as u64;
    i64::try_from(cooldown_millis.saturating_sub(elapsed)).unwrap_or(i64::MAX)
}

/// Local minutes since local midnight for the given fixed offset.
pub fn local_minute_of_day(now_millis: i64, utc_offset_minutes: i32) -> u32 {
    let shifted_millis = now_millis + i64::from(utc_offset_minutes) * 60 * 1000;
    let day_start = shifted_millis.div_euclid(24 * 60 * 60 * 1000) * 24 * 60 * 60 * 1000;
    let minute_in_day = (shifted_millis - day_start) / (60 * 1000);
    u32::try_from(minute_in_day).unwrap_or_default()
}

/// Epoch millis key of local midnight containing `now_millis`.
pub fn local_day_key(now_millis: i64, utc_offset_minutes: i32) -> i64 {
    let shifted_millis = now_millis + i64::from(utc_offset_minutes) * 60 * 1000;
    shifted_millis.div_euclid(24 * 60 * 60 * 1000)
}

/// Epoch millis of local midnight after the day containing `now_millis`.
pub fn next_local_day_start_after(
    now_millis: i64,
    utc_offset_minutes: i32,
    quiet_hours: QuietHours,
) -> i64 {
    let shifted_millis = now_millis + i64::from(utc_offset_minutes) * 60 * 1000;
    let next_local_day = (shifted_millis.div_euclid(24 * 60 * 60 * 1000) + 1) * 24 * 60 * 60 * 1000;
    let offset_millis = i64::from(utc_offset_minutes) * 60 * 1000;
    first_non_quiet_boundary(
        next_local_day - offset_millis,
        utc_offset_minutes,
        quiet_hours,
    )
}

/// Epoch millis at the end of the quiet interval that contains `now_millis`.
pub fn quiet_hours_end_after(
    now_millis: i64,
    utc_offset_minutes: i32,
    quiet_hours: QuietHours,
) -> i64 {
    let shifted_millis = now_millis + i64::from(utc_offset_minutes) * 60 * 1000;
    let local_day = shifted_millis.div_euclid(24 * 60 * 60 * 1000);
    let minute = (shifted_millis - local_day * 24 * 60 * 60 * 1000) / (60 * 1000);
    let quiet = quiet_hours;
    let end_boundary = if quiet.start_minute <= quiet.end_minute {
        let same_day_end =
            local_day * 24 * 60 * 60 * 1000 + i64::from(quiet.end_minute) * 60 * 1000;
        if minute >= i64::from(quiet.start_minute) && minute < i64::from(quiet.end_minute) {
            same_day_end
        } else {
            let prior_day = local_day - 1;
            prior_day * 24 * 60 * 60 * 1000 + i64::from(quiet.end_minute) * 60 * 1000
        }
    } else if minute >= i64::from(quiet.start_minute) {
        (local_day + 1) * 24 * 60 * 60 * 1000 + i64::from(quiet.end_minute) * 60 * 1000
    } else {
        local_day * 24 * 60 * 60 * 1000 + i64::from(quiet.end_minute) * 60 * 1000
    };
    let offset_millis = i64::from(utc_offset_minutes) * 60 * 1000;
    first_non_quiet_boundary(end_boundary - offset_millis, utc_offset_minutes, quiet)
}

/// Returns `true` when the local minute is in `[start, end)`; equal bounds disable the gate.
pub fn is_in_quiet_hours(local_minute: u32, quiet_hours: QuietHours) -> bool {
    let quiet = quiet_hours;
    if quiet.start_minute == quiet.end_minute {
        return false;
    }
    if quiet.start_minute < quiet.end_minute {
        local_minute >= quiet.start_minute && local_minute < quiet.end_minute
    } else {
        local_minute >= quiet.start_minute || local_minute < quiet.end_minute
    }
}

fn first_non_quiet_boundary(
    epoch_millis: i64,
    utc_offset_minutes: i32,
    quiet_hours: QuietHours,
) -> i64 {
    let minute = local_minute_of_day(epoch_millis, utc_offset_minutes);
    if !is_in_quiet_hours(minute, quiet_hours) {
        return epoch_millis;
    }
    quiet_hours_end_after(epoch_millis, utc_offset_minutes, quiet_hours)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contracts::notices::{DeferReason, InboxReason, Urgency};

    const CONFIG: NotificationPolicyConfig = NotificationPolicyConfig {
        normal_delta: 35,
        urgent_delta: 100,
        dismiss_penalty: 15,
        min_delta: 5,
        threshold: 75,
        cooldown_millis: 12 * 60 * 60 * 1000,
        daily_quota: 5,
        priority_cap: 1_000_000,
        quiet_hours: QuietHours {
            start_minute: 22 * 60 + 30,
            end_minute: 7 * 60 + 30,
            utc_offset_minutes: 8 * 60,
        },
    };

    fn state(priority_score: u32) -> TopicState {
        TopicState {
            priority_score,
            dismiss_count: 0,
            last_notice_at_millis: None,
        }
    }

    fn hour(hour: u32) -> i64 {
        i64::from(hour) * 60 * 60 * 1000
    }

    fn utc_millis(local_hour: u32) -> i64 {
        hour(local_hour) - i64::from(CONFIG.quiet_hours.utc_offset_minutes) * 60 * 1000
    }

    #[test]
    fn threshold_74_is_below_75_passes_76_passes() {
        let decisions = [74, 75, 76].map(|priority_score| {
            evaluate(
                &state(priority_score),
                false,
                Urgency::Normal,
                hour(10),
                0,
                true,
                &CONFIG,
            )
        });
        assert_eq!(
            decisions,
            [
                GateDecision::Inbox {
                    reason: InboxReason::BelowThreshold
                },
                GateDecision::Notice,
                GateDecision::Notice,
            ]
        );
    }

    #[test]
    fn dismiss_penalty_0_1_many_min_delta_5() {
        assert_eq!(effective_delta(35, 0, 5), Some(35));
        assert_eq!(effective_delta(35, 1, 5), Some(20));
        assert_eq!(effective_delta(35, 3, 5), Some(5));
        assert_eq!(effective_delta(100, 100, 5), Some(5));
        assert_eq!(effective_delta(100, u32::MAX, 5), None);
    }

    #[test]
    fn effective_delta_overflow_is_rejected() {
        let topic = TopicState {
            priority_score: u32::MAX,
            dismiss_count: u32::MAX,
            last_notice_at_millis: None,
        };
        assert_eq!(
            accumulate(&topic, u32::MAX, &CONFIG),
            Err(NoticeError::TooLarge)
        );
        let capped = TopicState {
            priority_score: CONFIG.priority_cap,
            dismiss_count: 0,
            last_notice_at_millis: None,
        };
        assert_eq!(
            accumulate(&capped, 100, &CONFIG),
            Err(NoticeError::TooLarge)
        );
    }

    #[test]
    fn quiet_hours_boundaries() {
        assert!(is_in_quiet_hours(
            local_minute_of_day(utc_millis(23), CONFIG.quiet_hours.utc_offset_minutes),
            CONFIG.quiet_hours
        ));
        assert!(is_in_quiet_hours(
            local_minute_of_day(
                utc_millis(23) - 60_000,
                CONFIG.quiet_hours.utc_offset_minutes
            ),
            CONFIG.quiet_hours
        ));
        assert!(!is_in_quiet_hours(
            local_minute_of_day(utc_millis(8), CONFIG.quiet_hours.utc_offset_minutes),
            CONFIG.quiet_hours
        ));
        assert!(!is_in_quiet_hours(
            local_minute_of_day(
                utc_millis(8) - 60_000,
                CONFIG.quiet_hours.utc_offset_minutes
            ),
            CONFIG.quiet_hours
        ));
    }

    #[test]
    fn quiet_hours_cross_midnight() {
        assert!(is_in_quiet_hours(22 * 60 + 30, CONFIG.quiet_hours));
        assert!(is_in_quiet_hours(7 * 60 + 29, CONFIG.quiet_hours));
        assert!(!is_in_quiet_hours(7 * 60 + 30, CONFIG.quiet_hours));
        assert!(!is_in_quiet_hours(22 * 60 + 29, CONFIG.quiet_hours));
    }

    #[test]
    fn quiet_hours_fixed_offset_day_rollover() {
        assert_eq!(local_minute_of_day(0, 0), 0);
        assert_eq!(
            local_minute_of_day(23 * 60 * 60 * 1000 - 1, 0),
            22 * 60 + 59
        );
        assert_eq!(local_minute_of_day(24 * 60 * 60 * 1000, 0), 0);
        assert_eq!(local_day_key(24 * 60 * 60 * 1000, 0), 1);
        assert_eq!(local_day_key(24 * 60 * 60 * 1000 - 1, 0), 0);
        assert_eq!(
            quiet_hours_end_after(hour(6), -5 * 60, CONFIG.quiet_hours),
            hour(12) + 30 * 60 * 1000
        );
    }

    #[test]
    fn topic_and_dedupe_identities_are_deterministic() {
        assert_eq!(directory_topic_path("root/child/file.txt"), "root/child");
        assert_eq!(directory_topic_path("file.txt"), "");
        assert_eq!(topic_id("docs", "").as_str(), "docs/");
        let first = dedupe_key("docs", "a", &[1; 32]);
        assert_eq!(first, dedupe_key("docs", "a", &[1; 32]));
        assert_ne!(first, dedupe_key("docs", "a", &[2; 32]));
    }

    #[test]
    fn deferred_and_inbox_reasons_follow_gate_order() {
        let quiet = state(100);
        assert_eq!(
            evaluate(&quiet, false, Urgency::Normal, hour(23), 0, true, &CONFIG),
            GateDecision::Deferred {
                reason: DeferReason::QuietHours,
                deliver_after_millis: hour(23) + 30 * 60 * 1000,
            }
        );
        let quota = state(100);
        assert_eq!(
            evaluate(
                &quota,
                false,
                Urgency::Normal,
                hour(10),
                CONFIG.daily_quota,
                true,
                &CONFIG
            ),
            GateDecision::Deferred {
                reason: DeferReason::DailyQuota,
                deliver_after_millis: hour(23) + 30 * 60 * 1000,
            }
        );
        let channel = state(100);
        assert_eq!(
            evaluate(
                &channel,
                false,
                Urgency::Normal,
                hour(10),
                0,
                false,
                &CONFIG
            ),
            GateDecision::Inbox {
                reason: InboxReason::NoChannel,
            }
        );
        assert_eq!(
            evaluate(
                &state(0),
                false,
                Urgency::Urgent,
                hour(23),
                100,
                false,
                &CONFIG
            ),
            GateDecision::Inbox {
                reason: InboxReason::NoChannel
            }
        );
    }

    #[test]
    fn configured_dismiss_penalty_changes_accumulation() {
        let mut config = CONFIG;
        config.dismiss_penalty = 30;
        let topic = TopicState {
            priority_score: 0,
            dismiss_count: 1,
            last_notice_at_millis: None,
        };
        assert_eq!(
            accumulate(&topic, 35, &config)
                .expect("configured penalty")
                .priority_score,
            5
        );
    }

    #[test]
    fn duplicate_precedes_every_other_gate() {
        assert_eq!(
            evaluate(
                &state(100),
                true,
                Urgency::Urgent,
                hour(23),
                100,
                true,
                &CONFIG
            ),
            GateDecision::Duplicate
        );
    }

    #[test]
    fn config_validation_is_fail_closed() {
        let mut config = CONFIG;
        assert_eq!(config.validate(), Ok(()));
        config.threshold = 0;
        assert!(config.validate().is_err());
        config = CONFIG;
        config.daily_quota = 0;
        assert!(config.validate().is_err());
        config = CONFIG;
        config.min_delta = 0;
        assert!(config.validate().is_err());
        config = CONFIG;
        config.priority_cap = 99;
        assert!(config.validate().is_err());
        config = CONFIG;
        config.quiet_hours.start_minute = 23 * 60 + 59;
        config.quiet_hours.end_minute = 23 * 60 + 59;
        assert_eq!(config.validate(), Ok(()));
    }
}
