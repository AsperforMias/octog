// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! `option_env!("OCTOG_COMMIT")` is read at compile time and cargo does not rebuild when only an
//! environment variable changes. Without this declaration a binary rebuilt after a rollback could
//! still embed the previous commit (RFC 0269 §1).

fn main() {
    println!("cargo:rerun-if-env-changed=OCTOG_COMMIT");
}
