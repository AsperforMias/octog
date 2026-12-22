// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

// 中文注释：测试不得读取用户主目录环境变量，此行用于验证偏移对齐。
#[test]
fn home_environment_after_unicode_comment() {
    let _ = std::env::var("HOME");
}
