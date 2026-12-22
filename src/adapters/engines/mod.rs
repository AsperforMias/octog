// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Engine adapters (spec §2.2, RFC 0012).
//!
//! Phase 1 ships the registry, the router and the ACP engine here; the model-provider engine lands
//! in the following change of the same phase.

pub mod acp;
pub mod engine_selector;
pub mod llm;
pub mod registry;
