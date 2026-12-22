// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Regression corpus for the test isolation check (spec §3.3).
//!
//! Each directory under `tests/isolation_fixtures/` pairs a `tree/` with the exact output the
//! check must produce (`expected/{exit_code,stdout,stderr}`), compared byte for byte.

use std::path::{Path, PathBuf};
use std::process::Command;

use octog_archcheck::Outcome;
use octog_archcheck::isolation::run;

/// Number of cases the corpus must contain. A shrunk corpus is a failure, not a smaller run.
const EXPECTED_CASES: usize = 8;

fn fixtures_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("isolation_fixtures")
}

fn cases() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(fixtures_dir())
        .expect("isolation fixtures directory is readable")
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.join("tree").is_dir())
        .collect();
    dirs.sort();
    dirs
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|error| {
        panic!("cannot read {}: {error}", path.display());
    })
}

fn compare(
    outcome: &Outcome,
    expected_code: u8,
    expected_stdout: &str,
    expected_stderr: &str,
) -> Result<(), String> {
    if outcome.exit_code != expected_code {
        return Err(format!(
            "exit code: expected {expected_code}, got {}",
            outcome.exit_code
        ));
    }
    if outcome.stdout != expected_stdout {
        return Err(format!(
            "stdout differs:\n--- expected ---\n{expected_stdout}\n--- actual ---\n{}",
            outcome.stdout
        ));
    }
    if outcome.stderr != expected_stderr {
        return Err(format!(
            "stderr differs:\n--- expected ---\n{expected_stderr}\n--- actual ---\n{}",
            outcome.stderr
        ));
    }
    Ok(())
}

#[test]
fn every_isolation_fixture_matches_its_expected_output() {
    let cases = cases();
    assert_eq!(
        cases.len(),
        EXPECTED_CASES,
        "isolation fixture corpus size changed"
    );

    for case in &cases {
        let name = case.file_name().unwrap().to_string_lossy().into_owned();
        let expected_dir = case.join("expected");
        let expected_code: u8 = read(&expected_dir.join("exit_code"))
            .trim()
            .parse()
            .unwrap_or_else(|error| panic!("{name}: invalid exit code in expectation: {error}"));
        let outcome = run(&case.join("tree"));
        compare(
            &outcome,
            expected_code,
            &read(&expected_dir.join("stdout")),
            &read(&expected_dir.join("stderr")),
        )
        .unwrap_or_else(|error| panic!("{name}: {error}"));
    }
}

#[test]
fn binary_entry_point_matches_every_isolation_expectation() {
    let binary = env!("CARGO_BIN_EXE_octog-test-isolation");

    for case in cases() {
        let name = case.file_name().unwrap().to_string_lossy().into_owned();
        let output = Command::new(binary)
            .arg("--root")
            .arg(case.join("tree"))
            .output()
            .expect("binary runs");

        let expected_dir = case.join("expected");
        let code = output
            .status
            .code()
            .expect("process exited normally")
            .to_string();
        assert_eq!(
            code,
            read(&expected_dir.join("exit_code")).trim(),
            "{name}: unexpected exit code"
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            read(&expected_dir.join("stdout")),
            "{name}: binary stdout differs"
        );
        assert_eq!(
            String::from_utf8_lossy(&output.stderr),
            read(&expected_dir.join("stderr")),
            "{name}: binary stderr differs"
        );
    }
}
