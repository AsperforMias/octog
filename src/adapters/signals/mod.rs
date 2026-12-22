// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Signal source adapters (RFC 0229).
//!
//! Feed sources fetch JSON Feed 1.1 documents over HTTPS; every target decision goes through
//! the allow list in [`address`], so host names and IP literals share one decision.

pub mod address;
pub mod directory;
pub mod feed;
