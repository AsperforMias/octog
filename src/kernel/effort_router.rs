// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Effort tier router (spec §2.3).
//!
//! The input is "track + complexity + optional explicit user directive + policy ceiling" and
//! the output is one concrete tier plus the reason it was chosen. The rules are pure
//! functions, exhaustively testable, with no environment access and no IO.
//!
//! # Rules (in priority order)
//!
//! 1. **Explicit directive wins**: when the user names a tier, that tier is used, still
//!    subject to the policy ceiling.
//! 2. **Tier by track and complexity**:
//!
//!    | Track | Trivial | Routine | Complex |
//!    | ---- | ------- | ------- | ------- |
//!    | Chat | Low     | Low     | Medium  |
//!    | Task | Low     | Medium  | High    |
//!
//!    The Chat track never defaults to `High`: interactive sessions optimize for first-token
//!    latency and `Medium` is enough for complex conversations; work that truly needs heavy
//!    reasoning should be dispatched to the Background Track.
//! 3. **No complexity signal**: use [`EffortPolicy::default_tier`].
//! 4. **Policy ceiling**: every result is clamped to [`EffortPolicy::max_tier`] and the
//!    [`EffortReason`] is marked as clamped, so it is observable whether the cost policy
//!    is taking effect.
//!
//! # Relation to `set_effort`
//!
//! Routing only decides which tier to **request**; the request itself is issued by
//! `AgentSession::set_effort`. When an Engine has no dynamic tiers, `set_effort` returns
//! `Ok(())` and ignores the request, so a routing result never interrupts the session
//! (spec §2.3).

use crate::contracts::models::{EffortTier, Track};

/// Task complexity signal, judged by the caller before dispatch.
///
/// It is routing input rather than domain state, so it does not live in `contracts`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Complexity {
    /// Lightweight: chit-chat, a single read-only query.
    Trivial,
    /// Routine: multiple steps with a clear path.
    Routine,
    /// Complex: needs planning, cross-file edits or long reasoning chains.
    Complex,
}

/// Tier selection policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EffortPolicy {
    /// Tier used when there is no complexity signal.
    pub default_tier: EffortTier,
    /// Global ceiling that no routing result may exceed.
    pub max_tier: EffortTier,
}

impl EffortPolicy {
    /// Builds a policy from a default tier and a ceiling; the default is clamped to the ceiling.
    pub const fn new(default_tier: EffortTier, max_tier: EffortTier) -> Self {
        Self {
            default_tier: default_tier.at_most(max_tier),
            max_tier,
        }
    }
}

impl Default for EffortPolicy {
    /// Default policy: `Low` by default, `High` ceiling (no extra cost restriction).
    fn default() -> Self {
        Self::new(EffortTier::Low, EffortTier::High)
    }
}

/// Why the final tier was chosen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EffortReason {
    /// Explicitly requested by the user, not clamped.
    Explicit,
    /// Explicitly requested by the user but clamped by the policy ceiling.
    ExplicitClamped,
    /// Derived from the track + complexity rule, not clamped.
    TrackRule,
    /// No complexity signal; the policy default was used (not clamped).
    PolicyDefault,
    /// The rule result was clamped by the policy ceiling.
    PolicyClamped,
}

/// One routing result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RoutedEffort {
    /// Final tier.
    pub tier: EffortTier,
    /// Why this tier was chosen.
    pub reason: EffortReason,
}

impl RoutedEffort {
    /// Whether the result was lowered because of the policy ceiling.
    pub const fn was_clamped(&self) -> bool {
        matches!(
            self.reason,
            EffortReason::ExplicitClamped | EffortReason::PolicyClamped
        )
    }
}

/// Routing input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EffortInput {
    /// Track that issued the call.
    pub track: Track,
    /// Complexity signal; `None` means the caller cannot tell.
    pub complexity: Option<Complexity>,
    /// Tier explicitly requested by the user (for example `/effort high`).
    pub explicit: Option<EffortTier>,
}

impl EffortInput {
    /// Builds an input carrying only the track and complexity.
    pub const fn new(track: Track, complexity: Complexity) -> Self {
        Self {
            track,
            complexity: Some(complexity),
            explicit: None,
        }
    }

    /// Overrides the tier explicitly requested by the user.
    pub const fn with_explicit(mut self, tier: EffortTier) -> Self {
        self.explicit = Some(tier);
        self
    }
}

/// Tier router. Holds the policy; routing itself is stateless.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EffortRouter {
    policy: EffortPolicy,
}

impl EffortRouter {
    /// Builds a router with the given policy.
    pub const fn new(policy: EffortPolicy) -> Self {
        Self { policy }
    }

    /// Current policy.
    pub const fn policy(&self) -> EffortPolicy {
        self.policy
    }

    /// Computes the tier. Pure: the same input always yields the same output.
    pub fn route(&self, input: &EffortInput) -> RoutedEffort {
        if let Some(explicit) = input.explicit {
            let tier = explicit.at_most(self.policy.max_tier);
            return RoutedEffort {
                tier,
                reason: if tier == explicit {
                    EffortReason::Explicit
                } else {
                    EffortReason::ExplicitClamped
                },
            };
        }

        let (base, reason) = match input.complexity {
            Some(complexity) => (track_rule(input.track, complexity), EffortReason::TrackRule),
            None => (self.policy.default_tier, EffortReason::PolicyDefault),
        };

        let tier = base.at_most(self.policy.max_tier);
        RoutedEffort {
            tier,
            reason: if tier == base {
                reason
            } else {
                EffortReason::PolicyClamped
            },
        }
    }
}

impl Default for EffortRouter {
    fn default() -> Self {
        Self::new(EffortPolicy::default())
    }
}

/// Baseline tier for track + complexity.
const fn track_rule(track: Track, complexity: Complexity) -> EffortTier {
    match (track, complexity) {
        (Track::Chat, Complexity::Trivial | Complexity::Routine) => EffortTier::Low,
        (Track::Chat, Complexity::Complex) => EffortTier::Medium,
        (Track::Task, Complexity::Trivial) => EffortTier::Low,
        (Track::Task, Complexity::Routine) => EffortTier::Medium,
        (Track::Task, Complexity::Complex) => EffortTier::High,
    }
}
