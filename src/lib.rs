// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! octog: core contracts and pure domain logic for the Agent execution lifecycle.
//!
//! Layering and dependency direction are enforced by `tools/archcheck`
//! (binary `octog-archcheck`, spec §3.2):
//!
//! - [`contracts`]: Ports and shared types; depends on no infrastructure crate;
//! - [`domain`]: deterministic domain logic (Task state machine); depends on `contracts` only;
//! - [`kernel`]: local rules and policy (effort routing, engine routing); depends on
//!   `contracts`/`domain` only;
//! - [`adapters`]: Engine adapters and, later, storage/MCP adapters; implement Ports;
//! - [`bootstrap`]: configuration loading and the single composition point.
//!
//! Phase 0 shipped the skeleton and the contracts. Phase 1 adds the Engine layer: an empty
//! registry plus a router now, the ACP and model-provider Engines in the following changes.
//! There is still no persistence and no scheduler.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod adapters;
pub mod bootstrap;
pub mod contracts;
pub mod domain;
pub mod kernel;
pub mod runtime;

/// Version of this crate (from `Cargo.toml`).
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
