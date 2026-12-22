// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! D-07 of RFC 0269 §12: `anchor` needs a valid identity but no expected boot identity, and
//! refuses every other case without writing the file.

mod common;

use common::{
    Repo, bind_ephemeral, child_command, config_text, free_port, parse, path, rebuild_command,
};
use octog_supervisor::adapters::anchor::FileAnchorStore;
use octog_supervisor::adapters::clock::SystemClock;
use octog_supervisor::adapters::git::CliGitCheckout;
use octog_supervisor::adapters::probe::ReqwestProber;
use octog_supervisor::bootstrap::run::{
    self, EXIT_ANCHOR_HEAD_IS_STABLE, EXIT_ANCHOR_PARENT_MISMATCH, EXIT_ANCHOR_SERVICE_UNHEALTHY,
};
use octog_supervisor::contracts::ConfigError;
use octog_supervisor::domain::decision::parse_anchor;

const FOREIGN: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

/// Serves one canned answer per request until aborted.
async fn serve(answer: String) -> (String, tokio::task::JoinHandle<()>) {
    let (bind, listener) = bind_ephemeral().await;
    let task = tokio::spawn(async move {
        let answer = answer.into_bytes();
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let mut request = [0u8; 1024];
            let _ = tokio::io::AsyncReadExt::read(&mut stream, &mut request).await;
            let _ = tokio::io::AsyncWriteExt::write_all(&mut stream, &answer).await;
        }
    });
    (bind, task)
}

fn http(status: &str, body: &str, extra: &str) -> String {
    format!(
        "HTTP/1.1 {status}\r\n{extra}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

fn json_answer(commit: &str, boot_id: &str) -> String {
    http(
        "200 OK",
        &format!(
            "{{\"status\":\"ok\",\"version\":\"x\",\"commit\":\"{commit}\",\"boot_id\":\"{boot_id}\"}}"
        ),
        "",
    )
}

async fn anchor(repo: &Repo, bind: &str) -> Result<run::AnchorOutcome, ConfigError> {
    anchor_at(repo, bind, &repo.data_dir).await
}

async fn anchor_at(
    repo: &Repo,
    bind: &str,
    data_dir: &std::path::Path,
) -> Result<run::AnchorOutcome, ConfigError> {
    let text = config_text(repo, bind, "true", "true");
    let config = parse(&text);
    run::anchor(
        &config,
        &ReqwestProber::new().expect("prober"),
        &CliGitCheckout::new(&config.checkout),
        &FileAnchorStore::new(data_dir),
        &SystemClock,
    )
    .await
}

fn anchor_text(repo: &Repo) -> String {
    std::fs::read_to_string(FileAnchorStore::new(&repo.data_dir).path()).expect("anchor written")
}

#[tokio::test]
async fn d07_anchor_requires_valid_identity_but_no_expected_boot_id() {
    let repo = Repo::new();
    // The service reports S with a boot identity the anchor never compares.
    let (bind, server) = serve(json_answer(&repo.stable, FOREIGN)).await;
    let outcome = anchor(&repo, &bind).await.expect("preflight");
    server.abort();
    assert_eq!(
        outcome.exit_code,
        run::EXIT_HEALTHY,
        "{:?} stable={} candidate={} head={} parent={}",
        outcome.diagnostics,
        repo.stable,
        repo.candidate,
        common::head(&repo.checkout),
        common::git(&repo.checkout, &["rev-parse", "HEAD^"]).trim()
    );
    assert_eq!(outcome.diagnostics.verdict, "AnchorWritten");
    let record = parse_anchor(&anchor_text(&repo)).expect("canonical JSON");
    assert_eq!(record.commit, repo.stable);
    assert_eq!(record.first_parent, repo.candidate);
    assert!(record.recorded_at_millis > 0);
    assert_eq!(
        outcome
            .diagnostics
            .observed
            .as_ref()
            .map(|o| o.boot_id.as_str()),
        Some(FOREIGN)
    );
    // The anchor is exactly what `run` rolls back to.
    let port = free_port();
    let bind = format!("127.0.0.1:{port}");
    let pidfile = repo.temp.path().join("pid");
    let text = config_text(
        &repo,
        &bind,
        &child_command(
            "after-marker",
            &repo.stable,
            &bind,
            &format!(
                "--marker {} --pidfile {}",
                path(&repo.temp.path().join("m")),
                path(&pidfile)
            ),
        ),
        &rebuild_command(&repo.temp.path().join("m")),
    );
    let outcome = common::supervise(&parse(&text), &repo.environment()).await;
    // The healthy restarted child is detached on purpose: end it before asserting.
    common::kill_process(common::pid_from(&pidfile));
    assert_eq!(
        outcome.exit_code,
        run::EXIT_HEALTHY,
        "{:?}",
        outcome.diagnostics
    );
    assert_eq!(repo.head(), repo.stable);
}

#[tokio::test]
async fn d07b_anchor_refuses_unhealthy_unknown_redirect_and_topology_mismatch() {
    let repo = Repo::new();
    let redirect = "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:1/healthz\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
    let unknown = json_answer("unknown", FOREIGN);
    let plain = http("200 OK", "ok", "");
    for answer in [redirect.to_owned(), unknown, plain] {
        let (bind, server) = serve(answer.clone()).await;
        let outcome = anchor(&repo, &bind).await.expect("preflight");
        server.abort();
        assert_eq!(
            outcome.exit_code, EXIT_ANCHOR_SERVICE_UNHEALTHY,
            "{answer:?}"
        );
        assert!(
            !FileAnchorStore::new(&repo.data_dir).path().exists(),
            "nothing written"
        );
    }
    // Nothing listens: unhealthy too.
    let port = free_port();
    let outcome = anchor(&repo, &format!("127.0.0.1:{port}"))
        .await
        .expect("preflight");
    assert_eq!(outcome.exit_code, EXIT_ANCHOR_SERVICE_UNHEALTHY);
    // HEAD == S: the service already runs the candidate.
    let (bind, server) = serve(json_answer(&repo.candidate, FOREIGN)).await;
    let outcome = anchor(&repo, &bind).await.expect("preflight");
    server.abort();
    assert_eq!(
        outcome.exit_code, EXIT_ANCHOR_HEAD_IS_STABLE,
        "{:?}",
        outcome.diagnostics
    );
    assert_eq!(outcome.diagnostics.reason, "HeadIsStable");
    // HEAD^ != S: the service is not the first parent of the checkout.
    let later = repo.advance_head();
    let (bind, server) = serve(json_answer(&repo.stable, FOREIGN)).await;
    let outcome = anchor(&repo, &bind).await.expect("preflight");
    server.abort();
    assert_eq!(
        outcome.exit_code, EXIT_ANCHOR_PARENT_MISMATCH,
        "{:?}",
        outcome.diagnostics
    );
    assert_eq!(repo.head(), later);
    assert!(
        !FileAnchorStore::new(&repo.data_dir).path().exists(),
        "still nothing written"
    );
    // An unwritable anchor is reported as such.
    let repo = Repo::new();
    let data_dir = repo.temp.path().join("file-not-dir");
    std::fs::write(&data_dir, "x").expect("file");
    let (bind, server) = serve(json_answer(&repo.stable, FOREIGN)).await;
    let outcome = anchor_at(&repo, &bind, &data_dir).await.expect("preflight");
    server.abort();
    assert_eq!(outcome.exit_code, run::EXIT_ANCHOR_WRITE_FAILED);
    assert_eq!(outcome.diagnostics.reason, "WriteFailed");
    // A checkout that is not the repository root fails the preflight.
    let sub = repo.checkout.join("sub");
    std::fs::create_dir_all(&sub).expect("sub");
    let text =
        config_text(&repo, &bind, "true", "true").replace(&path(&repo.checkout), &path(&sub));
    let config = parse(&text);
    let error = run::anchor(
        &config,
        &ReqwestProber::new().expect("prober"),
        &CliGitCheckout::new(&config.checkout),
        &FileAnchorStore::new(&repo.data_dir),
        &SystemClock,
    )
    .await
    .expect_err("preflight");
    assert!(
        matches!(&error, ConfigError::Invalid { key, .. } if key == "checkout"),
        "{error}"
    );
}
