// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Phase 21 Skill Tier files and the Git audit repository (RFC 0268 section 2).
//!
//! Pure filesystem and Git logic with no database access. The orchestration against the
//! evolution ledger lives in `runtime::evolution_skill`.

pub mod audit_repo;
pub mod catalog;
pub mod paths;
pub mod store;
