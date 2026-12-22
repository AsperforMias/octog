// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Re-exported connection primitive so callers do not depend on a deep module path.

pub use super::{begin_immediate, busy_as_conflict, migration_delta_after_second_run, open};
