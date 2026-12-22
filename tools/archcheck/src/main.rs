// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Command line entry point of the architecture gate.
//!
//! Usage: `octog-archcheck [--root <dir>]`
//!
//! Without `--root` the checker walks up from the current directory until it finds the workspace
//! `Cargo.toml`, so it can be run from any directory inside the repository. The exit code is `0`
//! when the architecture is clean and `1` when a violation is found.

#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::process::ExitCode;

use octog_archcheck::run;

const USAGE: &str = "usage: octog-archcheck [--root <dir>]\n";

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let mut root: Option<PathBuf> = None;

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "-h" | "--help" => {
                print!("{USAGE}");
                return ExitCode::SUCCESS;
            }
            "--root" => match args.next() {
                Some(value) => root = Some(PathBuf::from(value)),
                None => {
                    eprint!("{USAGE}");
                    return ExitCode::from(2);
                }
            },
            other => {
                if let Some(value) = other.strip_prefix("--root=") {
                    root = Some(PathBuf::from(value));
                } else {
                    eprint!("unknown argument `{other}`\n{USAGE}");
                    return ExitCode::from(2);
                }
            }
        }
    }

    let root = root.unwrap_or_else(discover_root);
    let outcome = run(&root);

    print!("{}", outcome.stdout);
    eprint!("{}", outcome.stderr);
    ExitCode::from(outcome.exit_code)
}

/// Walks up from the current directory to the workspace root.
fn discover_root() -> PathBuf {
    let start = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let mut current = start.clone();

    loop {
        let manifest = current.join("Cargo.toml");
        if let Ok(text) = std::fs::read_to_string(&manifest)
            && text.contains("[workspace]")
        {
            return current;
        }
        if !current.pop() {
            return start;
        }
    }
}
