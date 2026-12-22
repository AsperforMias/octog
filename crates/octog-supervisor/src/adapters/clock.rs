// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Wall clock and `tokio` sleeping behind the `Clock` Port.

use std::time::{SystemTime, UNIX_EPOCH};

use crate::contracts::{BoxFuture, Clock};

/// The system clock and tokio's timer.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_millis(&self) -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| {
                u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
            })
    }

    fn sleep(&self, millis: u64) -> BoxFuture<'static, ()> {
        Box::pin(tokio::time::sleep(std::time::Duration::from_millis(millis)))
    }
}
