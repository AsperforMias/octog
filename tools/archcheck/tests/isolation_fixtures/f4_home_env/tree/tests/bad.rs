// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

#[test]
fn home_environment_targeted() {
    let _ = std::env::var("HOME");
}
