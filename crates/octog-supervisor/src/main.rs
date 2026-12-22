// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Command line entry point of the Supervisor: it only hands the arguments to the composition
//! root and turns the resulting code into the process exit status.

#![forbid(unsafe_code)]

use std::process::ExitCode;

fn main() -> ExitCode {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    ExitCode::from(octog_supervisor::bootstrap::composition_root::cli(
        arguments,
    ))
}
