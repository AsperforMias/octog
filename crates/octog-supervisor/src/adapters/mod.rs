// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Adapters behind the Supervisor's Ports (RFC 0269 §11): child process spawn and tree reaping,
//! the redirect-rejecting health probe, the managed Git checkout, the anchor file and the clock.

pub mod anchor;
pub mod clock;
pub mod git;
pub mod probe;
pub mod process;
