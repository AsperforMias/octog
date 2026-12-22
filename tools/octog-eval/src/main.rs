// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Command line entry point of the evaluation harness.
//!
//! Usage:
//!
//! ```text
//! octog-eval run   [--repo-root <dir>] [--dataset-revision <sha>] [--report-dir <dir>]
//!                 [--repo <owner/name>] [--verification-level <level>] [--supersedes <id>]
//!                 <dataset.json>
//! octog-eval verify <report.json>...
//! ```
//!
//! Exit codes: `0` the run persisted a report (any outcome) or every report verified;
//! `1` the run was rejected before starting or a report failed verification; `2` argument error.
//! The outcome itself is in the report; the harness never turns `pass` into a release decision.

#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::process::ExitCode;

use octog_eval::report::{Outcome, VERIFICATION_LEVELS, load_and_verify};
use octog_eval::run::{RunOutcome, RunRequest, run};

const USAGE: &str = "usage: \
octog-eval run [--repo-root <dir>] [--dataset-revision <sha>] [--report-dir <dir>] \
[--repo <owner/name>] [--verification-level <level>] [--supersedes <report-id>] <dataset.json>\n\
       octog-eval verify <report.json>...\n";

fn main() -> ExitCode {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    let Some((command, rest)) = args.split_first() else {
        eprint!("{USAGE}");
        return ExitCode::from(2);
    };
    match command.as_str() {
        "-h" | "--help" => {
            print!("{USAGE}");
            ExitCode::SUCCESS
        }
        "run" => run_command(rest),
        "verify" => verify_command(rest),
        other => {
            eprint!("unknown command `{other}`\n{USAGE}");
            ExitCode::from(2)
        }
    }
}

struct Options {
    repo_root: Option<PathBuf>,
    dataset_revision: Option<String>,
    report_dir: Option<PathBuf>,
    repo: Option<String>,
    verification_level: Option<String>,
    supersedes: Option<String>,
}

fn run_command(args: &[String]) -> ExitCode {
    let mut options = Options {
        repo_root: None,
        dataset_revision: None,
        report_dir: None,
        repo: None,
        verification_level: None,
        supersedes: None,
    };
    let mut positional = Vec::new();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--repo-root" => options.repo_root = Some(PathBuf::from(next(arg, &mut iter))),
            "--dataset-revision" => options.dataset_revision = Some(next(arg, &mut iter)),
            "--report-dir" => options.report_dir = Some(PathBuf::from(next(arg, &mut iter))),
            "--repo" => options.repo = Some(next(arg, &mut iter)),
            "--verification-level" => options.verification_level = Some(next(arg, &mut iter)),
            "--supersedes" => options.supersedes = Some(next(arg, &mut iter)),
            other if other.starts_with("--") => {
                eprint!("unknown option `{other}`\n{USAGE}");
                return ExitCode::from(2);
            }
            positional_path => positional.push(positional_path.to_string()),
        }
    }
    let [dataset] = positional.as_slice() else {
        eprint!("exactly one dataset.json is required\n{USAGE}");
        return ExitCode::from(2);
    };

    let dataset_path = PathBuf::from(dataset);
    let repo_root = options.repo_root.unwrap_or_else(discover_root);
    let report_dir = options
        .report_dir
        .unwrap_or_else(|| repo_root.join("target").join("octog-eval").join("reports"));
    let repo = options.repo.unwrap_or_else(|| "octog/octog".to_string());
    let verification_level = options
        .verification_level
        .unwrap_or_else(|| "library".to_string());
    if !VERIFICATION_LEVELS.contains(&verification_level.as_str()) {
        eprintln!(
            "verification level `{verification_level}` is not one of {VERIFICATION_LEVELS:?}"
        );
        return ExitCode::from(2);
    }

    let request = RunRequest {
        repo_root: &repo_root,
        dataset_path: &dataset_path,
        report_dir: &report_dir,
        repo: &repo,
        dataset_revision: options.dataset_revision.as_deref(),
        verification_level: &verification_level,
        // The Phase 24 harness has no runtime configuration beyond the CLI; the digest binds
        // that empty configuration so a later configured run is a different report.
        runtime_config: serde_json::json!({ "mode": "cli", "configured": false }),
        supersedes: options.supersedes.as_deref(),
        manifest: None,
        cancel: None,
    };

    match run(&request) {
        RunOutcome::Persisted { report, path } => {
            println!(
                "outcome={} report_id={} execution_id={} verification_level={} cases={} expectations_met={} regressions_detected={} path={}",
                report.evaluation_outcome.as_str(),
                report.report_id,
                report.execution_id,
                report.verification_level,
                report.aggregate_scores.cases,
                report.aggregate_scores.expectations_met,
                report.aggregate_scores.regressions_detected,
                path.display()
            );
            // The outcome is reported, not acted on. A release gate consumes the report.
            ExitCode::SUCCESS
        }
        RunOutcome::Rejected(err) => {
            eprintln!("rejected: {err}");
            ExitCode::from(1)
        }
        RunOutcome::Cancelled => {
            eprintln!("cancelled: no report was written");
            ExitCode::from(1)
        }
    }
}

fn verify_command(args: &[String]) -> ExitCode {
    if args.is_empty() {
        eprint!("at least one report is required\n{USAGE}");
        return ExitCode::from(2);
    }
    let mut failed = false;
    for path in args {
        match load_and_verify(PathBuf::from(path).as_path()) {
            Ok(report) => {
                let gate = if report.evaluation_outcome == Outcome::Inconclusive {
                    "not_passing"
                } else {
                    report.evaluation_outcome.as_str()
                };
                println!(
                    "verified report_id={} outcome={} release_gate_view={} verification_level={}",
                    report.report_id,
                    report.evaluation_outcome.as_str(),
                    gate,
                    report.verification_level
                );
            }
            Err(err) => {
                eprintln!("{path}: {err}");
                failed = true;
            }
        }
    }
    if failed {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    }
}

fn next<'a>(flag: &str, iter: &mut impl Iterator<Item = &'a String>) -> String {
    match iter.next() {
        Some(value) => value.clone(),
        None => {
            eprint!("{flag} requires a value\n{USAGE}");
            std::process::exit(2);
        }
    }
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
