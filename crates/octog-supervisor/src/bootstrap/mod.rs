// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Assembly of the Supervisor: `run.rs` drives the decision core over the Ports and
//! `composition_root.rs` is the only file that names the concrete adapters.

pub mod composition_root;
pub mod run;
