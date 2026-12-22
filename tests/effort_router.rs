// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! EffortRouter routing tests (spec §17.1).

use octog::contracts::models::{EffortTier, Track};
use octog::kernel::effort_router::{
    Complexity, EffortInput, EffortPolicy, EffortReason, EffortRouter,
};

/// Baseline tier table for track + complexity.
#[test]
fn track_and_complexity_table() {
    let router = EffortRouter::default();

    let cases = [
        (Track::Chat, Complexity::Trivial, EffortTier::Low),
        (Track::Chat, Complexity::Routine, EffortTier::Low),
        (Track::Chat, Complexity::Complex, EffortTier::Medium),
        (Track::Task, Complexity::Trivial, EffortTier::Low),
        (Track::Task, Complexity::Routine, EffortTier::Medium),
        (Track::Task, Complexity::Complex, EffortTier::High),
    ];

    for (track, complexity, expected) in cases {
        let routed = router.route(&EffortInput::new(track, complexity));
        assert_eq!(routed.tier, expected, "{track}/{complexity:?}");
        assert_eq!(routed.reason, EffortReason::TrackRule);
        assert!(!routed.was_clamped());
    }
}

/// An explicit directive takes precedence over the track rule.
#[test]
fn explicit_tier_wins() {
    let router = EffortRouter::default();

    let routed = router
        .route(&EffortInput::new(Track::Chat, Complexity::Trivial).with_explicit(EffortTier::High));

    assert_eq!(routed.tier, EffortTier::High);
    assert_eq!(routed.reason, EffortReason::Explicit);
    assert!(!routed.was_clamped());
}

/// An explicit directive is still bounded by the policy ceiling and marked as clamped.
#[test]
fn explicit_tier_is_clamped_by_policy() {
    let router = EffortRouter::new(EffortPolicy::new(EffortTier::Low, EffortTier::Medium));

    let routed = router
        .route(&EffortInput::new(Track::Task, Complexity::Complex).with_explicit(EffortTier::High));

    assert_eq!(routed.tier, EffortTier::Medium);
    assert_eq!(routed.reason, EffortReason::ExplicitClamped);
    assert!(routed.was_clamped());
}

/// Without a complexity signal the policy default is used.
#[test]
fn unknown_complexity_uses_policy_default() {
    let router = EffortRouter::new(EffortPolicy::new(EffortTier::Medium, EffortTier::High));

    let routed = router.route(&EffortInput {
        track: Track::Task,
        complexity: None,
        explicit: None,
    });

    assert_eq!(routed.tier, EffortTier::Medium);
    assert_eq!(routed.reason, EffortReason::PolicyDefault);
    assert!(!routed.was_clamped());
}

/// Results of the track rule are clamped by the policy ceiling as well.
#[test]
fn track_rule_is_clamped_by_policy() {
    let router = EffortRouter::new(EffortPolicy::new(EffortTier::Low, EffortTier::Low));

    let routed = router.route(&EffortInput::new(Track::Task, Complexity::Complex));

    assert_eq!(routed.tier, EffortTier::Low);
    assert_eq!(routed.reason, EffortReason::PolicyClamped);
    assert!(routed.was_clamped());
}

/// Constructing a policy already clamps the default tier to the ceiling.
#[test]
fn policy_constructor_clamps_default_tier() {
    let policy = EffortPolicy::new(EffortTier::High, EffortTier::Low);
    assert_eq!(policy.default_tier, EffortTier::Low);
    assert_eq!(policy.max_tier, EffortTier::Low);
}

/// Routing is pure: the same input always yields the same output.
#[test]
fn routing_is_deterministic() {
    let router = EffortRouter::default();
    let input = EffortInput::new(Track::Task, Complexity::Routine);

    let first = router.route(&input);
    for _ in 0..16 {
        assert_eq!(router.route(&input), first);
    }
}

/// The Chat track never defaults to High.
#[test]
fn interactive_track_never_defaults_to_high() {
    let router = EffortRouter::default();

    for complexity in [
        Complexity::Trivial,
        Complexity::Routine,
        Complexity::Complex,
    ] {
        let routed = router.route(&EffortInput::new(Track::Chat, complexity));
        assert!(routed.tier < EffortTier::High);
    }
}
