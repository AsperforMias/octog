// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! `reasoning_effort` capability negotiation (RFC 0012 §5.4).
//!
//! The table is an **allowlist**, not a denylist: a provider that is not named here does not get
//! the field, so a new model can never be opted into a parameter by accident. Sending
//! `reasoning_effort` to an endpoint that does not accept it is not a cosmetic problem — some
//! compatible providers answer 400 and the turn dies, so "guess and send" fails loudly on the
//! wrong models and silently ignores the parameter on the right ones.

use super::config::ProviderKind;

/// Whether `reasoning_effort` may be sent for this provider and model.
///
/// `declared` is the operator's explicit claim for an OpenAI-compatible endpoint; it is ignored
/// for OpenAI itself, whose support follows the model family.
pub fn supports_reasoning_effort(provider: ProviderKind, model: &str, declared: bool) -> bool {
    match provider {
        ProviderKind::OpenAi => is_openai_reasoning_model(model),
        ProviderKind::OpenAiCompatible => declared,
    }
}

/// The o-series and the gpt-5 family accept `reasoning_effort`; nothing else does.
///
/// RFC 0012 §5.4 writes the o-series as `o*`. Read literally, that would include any model whose
/// name starts with `o`; it is implemented as "`o` followed by a digit" (o1, o3, o4-mini) so an
/// unrelated future name cannot opt itself in.
fn is_openai_reasoning_model(model: &str) -> bool {
    let lowered = model.to_ascii_lowercase();
    if lowered.starts_with("gpt-5") {
        return true;
    }
    let mut chars = lowered.chars();
    matches!(chars.next(), Some('o')) && matches!(chars.next(), Some(c) if c.is_ascii_digit())
}
