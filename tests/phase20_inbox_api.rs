// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Phase 20 Inbox HTTP API, manual actions and notice DLP acceptance tests (RFC 0246 section 9).

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use octog::adapters::http::inbox_router;
use octog::adapters::storage::sqlite::notices::SqliteNoticeRepository;
use octog::adapters::storage::sqlite::{migration_delta_after_second_run, open};
use octog::bootstrap::{Config, build_persistent};
use octog::contracts::errors::StorageError;
use octog::contracts::notices::{InboxAction, NoticeRepository};
use octog::contracts::signals::{ExternalSignal, SignalSourceId, SignalSourceKind};
use octog::kernel::notice_headline::sanitise_notice_headline;
use octog::runtime::notice_worker::{NoticeGate, NoticeMetrics};
use octog::runtime::notification_policy::NotificationPolicyConfig;
use serde_json::{Value, json};
use sqlx::SqlitePool;
use tempfile::TempDir;
use tower::ServiceExt;

const HOUR: i64 = 60 * 60 * 1000;
const SECRET: &str = "token=s3cr3t-value Bearer bearer-value AKIAIOSFODNN7EXAMPLE \
                      C:\\Users\\bob\\private.txt \\\\fileserver\\share\\plan.doc /etc/passwd \
                      -----BEGIN PRIVATE KEY-----";

async fn database() -> (TempDir, SqlitePool) {
    let temp = TempDir::new().expect("tempdir");
    let pool = open(&temp.path().join("octog.db")).await.expect("open");
    migration_delta_after_second_run(&pool)
        .await
        .expect("migrate");
    (temp, pool)
}

async fn send(app: axum::Router, request: Request<Body>) -> (StatusCode, Value) {
    let response = app.oneshot(request).await.expect("dispatch request");
    let status = response.status();
    let body = response
        .into_body()
        .collect()
        .await
        .expect("read response body")
        .to_bytes();
    let value = serde_json::from_slice(&body).expect("decode response body");
    (status, value)
}

fn post(uri: &str) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri(uri)
        .header("content-type", "application/json")
        .body(Body::empty())
        .expect("build request")
}

async fn gate(pool: &SqlitePool, config: NotificationPolicyConfig) -> Arc<NoticeGate> {
    Arc::new(
        NoticeGate::new(
            Arc::new(SqliteNoticeRepository::new(pool.clone())),
            config,
            false,
            Arc::new(NoticeMetrics::default()),
        )
        .expect("gate"),
    )
}

async fn offer(gate: &NoticeGate, key: &str, digest: u8, headline: &str, now: i64) {
    let signal = ExternalSignal {
        source_id: SignalSourceId::new("docs").expect("source id"),
        key: key.to_string(),
        content_digest: [digest; 32],
        headline: headline.to_string(),
        observed_at_millis: now,
    };
    gate.process(
        &SignalSourceId::new("docs").expect("source id"),
        SignalSourceKind::Directory,
        octog::contracts::notices::Urgency::Normal,
        &[signal],
        now,
    )
    .await
    .expect("process signals");
}

/// Seeds Inbox intents directly so ordering and pagination do not depend on gate timing.
async fn seed_inbox(pool: &SqlitePool, intent_id: &str, created_at_millis: i64, state: &str) {
    sqlx::query(
        "INSERT OR IGNORE INTO notice_topics \
         (topic_id, source_id, urgency, priority_score, dismiss_count, last_notice_at_millis, \
          updated_at_millis) VALUES ('topic', 'docs', 'normal', 0, 0, NULL, 0)",
    )
    .execute(pool)
    .await
    .expect("seed topic");
    sqlx::query(
        "INSERT INTO notice_intents \
         (intent_id, topic_id, urgency, dedupe_key, headline, state, reason, \
          deliver_after_millis, created_at_millis, updated_at_millis) \
         VALUES (?, 'topic', 'normal', ?, ?, ?, 'below_threshold', NULL, ?, ?)",
    )
    .bind(intent_id)
    .bind(format!("dedupe-{intent_id}"))
    .bind(format!("headline of {intent_id}"))
    .bind(state)
    .bind(created_at_millis)
    .bind(created_at_millis)
    .execute(pool)
    .await
    .expect("seed intent");
}

async fn topic_state(pool: &SqlitePool) -> (i64, i64) {
    sqlx::query_as::<_, (i64, i64)>("SELECT priority_score, dismiss_count FROM notice_topics")
        .fetch_one(pool)
        .await
        .expect("topic state")
}

async fn all_text(pool: &SqlitePool) -> String {
    let headlines = sqlx::query_scalar::<_, String>("SELECT headline FROM notice_intents")
        .fetch_all(pool)
        .await
        .expect("headlines");
    let events = sqlx::query_scalar::<_, String>("SELECT payload FROM notice_events")
        .fetch_all(pool)
        .await
        .expect("events");
    format!("{}{}", headlines.join(" "), events.join(" "))
}

#[tokio::test]
async fn dlp_strips_credentials_paths_and_long_lines() {
    let (_temp, pool) = database().await;
    let repository = Arc::new(SqliteNoticeRepository::new(pool.clone()));
    let gate = gate(&pool, NotificationPolicyConfig::default()).await;
    offer(
        &gate,
        "topic/a",
        1,
        &format!("release notes: {SECRET}"),
        12 * HOUR,
    )
    .await;

    let sanitised = sanitise_notice_headline(&format!("release notes: {SECRET}"));
    for secret in [
        "s3cr3t-value",
        "bearer-value",
        "AKIAIOSFODNN7EXAMPLE",
        "bob",
        "fileserver",
        "passwd",
        "BEGIN",
    ] {
        assert!(
            !sanitised.contains(secret),
            "{secret} must be stripped: {sanitised}"
        );
    }
    assert_eq!(
        sanitised,
        "release notes: [credential] [credential] [credential] [path] [path] [path] [credential]"
    );
    // A plain long line is already cut to 512 bytes by the Phase 19 sanitiser; the notice
    // fallback is reached when the markers themselves push the result past the limit.
    assert_eq!(sanitise_notice_headline(&"x".repeat(600)).len(), 512);
    assert_eq!(
        sanitise_notice_headline(&vec!["/a/b"; 200].join(" ")),
        "[redacted]"
    );

    let stored = all_text(&pool).await;
    assert!(
        stored.contains("[credential]"),
        "the sanitised form is persisted"
    );
    for secret in [
        "s3cr3t-value",
        "bearer-value",
        "AKIAIOSFODNN7EXAMPLE",
        "bob",
        "passwd",
    ] {
        assert!(
            !stored.contains(secret),
            "{secret} leaked into the ledger: {stored}"
        );
    }

    // Rows written before the DLP existed are sanitised on the way out of the Inbox too.
    sqlx::query("UPDATE notice_intents SET headline = ?")
        .bind(format!("legacy {SECRET}"))
        .execute(&pool)
        .await
        .expect("legacy row");
    let (status, body) = send(
        inbox_router(repository),
        Request::get("/api/inbox")
            .body(Body::empty())
            .expect("build request"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let headline = body["items"][0]["headline"].as_str().expect("headline");
    assert!(headline.starts_with("legacy [credential]"), "{headline}");
    assert!(!headline.contains("s3cr3t-value"));
}

/// Length of one `tracing::…!( … )` invocation, following parentheses so a nested call such as
/// `key = ?digest(x)` does not end the scan early.
fn macro_invocation_end(source: &str) -> usize {
    let open = source
        .find('(')
        .expect("macro invocation opens a parenthesis");
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for (index, character) in source.char_indices().skip_while(|(index, _)| *index < open) {
        if in_string {
            if escaped {
                escaped = false;
            } else if character == '\\' {
                escaped = true;
            } else if character == '"' {
                in_string = false;
            }
            continue;
        }
        match character {
            '"' => in_string = true,
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return index + 1;
                }
            }
            _ => {}
        }
    }
    source.len()
}

#[test]
fn logs_never_contain_headline() {
    // No log subscriber is shipped in the workspace, so the guarantee is pinned statically: no
    // `tracing` macro invocation in the notice pipeline may mention `headline`.
    let sources = [
        include_str!("../src/runtime/notice_worker.rs"),
        include_str!("../src/runtime/signal_monitor.rs"),
        include_str!("../src/adapters/http/inbox_api.rs"),
        include_str!("../src/adapters/storage/sqlite/notices.rs"),
    ];
    for source in sources {
        let mut rest = source;
        while let Some(start) = rest.find("tracing::") {
            let invocation = &rest[start..];
            let end = macro_invocation_end(invocation);
            assert!(
                !invocation[..end].contains("headline"),
                "log statement must not carry the headline: {}",
                &invocation[..end]
            );
            rest = &invocation[end..];
        }
    }
}

#[tokio::test]
async fn inbox_lists_newest_first_with_keyset_pagination() {
    let (_temp, pool) = database().await;
    for (index, millis) in [5, 1, 9, 3, 7, 9].into_iter().enumerate() {
        seed_inbox(&pool, &format!("intent-{index}"), millis, "inbox").await;
    }
    seed_inbox(&pool, "closed-intent", 100, "closed").await;
    seed_inbox(&pool, "queued-intent", 100, "queued").await;
    let app = inbox_router(Arc::new(SqliteNoticeRepository::new(pool.clone())));

    let (status, first) = send(
        app.clone(),
        Request::get("/api/inbox?limit=3")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let ids = |page: &Value| {
        page["items"]
            .as_array()
            .expect("items")
            .iter()
            .map(|item| item["intent_id"].as_str().expect("intent id").to_string())
            .collect::<Vec<_>>()
    };
    assert_eq!(ids(&first), ["intent-5", "intent-2", "intent-4"]);
    assert_eq!(first["items"][0]["state"], "inbox");
    assert_eq!(first["items"][0]["reason"], "below_threshold");
    let next = first["next"].as_object().expect("next cursor");
    assert_eq!(next["intent_id"], "intent-4");
    assert_eq!(next["created_at_millis"], 7);

    let (status, second) = send(
        app.clone(),
        Request::get(format!(
            "/api/inbox?limit=3&before_created_at_millis={}&before_intent_id={}",
            next["created_at_millis"],
            next["intent_id"].as_str().expect("cursor intent id")
        ))
        .body(Body::empty())
        .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(ids(&second), ["intent-0", "intent-3", "intent-1"]);
    assert!(second["next"].is_null(), "the Inbox is exhausted");

    // The cursor is exclusive on both columns: a tie on `created_at_millis` must not skip or
    // repeat the entry that shares the cursor timestamp.
    let (status, tie) = send(
        app.clone(),
        Request::get("/api/inbox?limit=1")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(ids(&tie), ["intent-5"]);
    let cursor = &tie["next"];
    let (status, after_tie) = send(
        app.clone(),
        Request::get(format!(
            "/api/inbox?limit=1&before_created_at_millis={}&before_intent_id={}",
            cursor["created_at_millis"],
            cursor["intent_id"].as_str().expect("cursor intent id")
        ))
        .body(Body::empty())
        .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(ids(&after_tie), ["intent-2"]);

    for query in [
        "limit=0",
        "limit=201",
        "limit=x",
        "before_intent_id=intent-4",
    ] {
        let (status, body) = send(
            app.clone(),
            Request::get(format!("/api/inbox?{query}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{query}");
        assert_eq!(body["error"], "invalid_inbox_request");
    }
}

#[tokio::test]
async fn close_and_ignore_are_idempotent() {
    let (_temp, pool) = database().await;
    seed_inbox(&pool, "close-me", 10, "inbox").await;
    seed_inbox(&pool, "ignore-me", 20, "inbox").await;
    seed_inbox(&pool, "still-queued", 30, "queued").await;
    // Closed by a manual review, never an Inbox fact.
    seed_inbox(&pool, "review-closed", 40, "closed").await;
    let app = inbox_router(Arc::new(SqliteNoticeRepository::new(pool.clone())));

    for _ in 0..2 {
        let (status, body) = send(app.clone(), post("/api/inbox/close-me/close")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["intent_id"], "close-me");
        assert_eq!(body["state"], "closed");
    }
    for _ in 0..2 {
        let (status, body) = send(app.clone(), post("/api/inbox/ignore-me/ignore")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["state"], "closed");
    }
    // `ignore` after `close` still records the penalty exactly once per intent; a repeated
    // ignore never raises it again.
    let (status, body) = send(app.clone(), post("/api/inbox/close-me/ignore")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, _) = send(app.clone(), post("/api/inbox/close-me/ignore")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        topic_state(&pool).await.1,
        2,
        "each intent raises the ignore count at most once"
    );

    let operations: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM notice_operations")
        .fetch_one(&pool)
        .await
        .expect("operations");
    assert_eq!(operations, 0, "manual actions create no Operation");
    let events = sqlx::query_as::<_, (String, String, String)>(
        "SELECT event_kind, intent_id, payload FROM notice_events \
         ORDER BY event_kind, intent_id",
    )
    .fetch_all(&pool)
    .await
    .expect("events");
    let kinds = events
        .iter()
        .map(|(kind, intent_id, _)| format!("{kind}:{intent_id}"))
        .collect::<Vec<_>>();
    assert_eq!(
        kinds,
        [
            "inbox_closed:close-me",
            "inbox_ignored:close-me",
            "inbox_ignored:ignore-me",
        ]
    );
    assert!(
        events
            .iter()
            .all(|(_, _, payload)| !payload.contains("headline"))
    );
    assert!(events[0].2.contains("\"ignored\":false"));
    assert!(
        events[1..]
            .iter()
            .all(|(_, _, payload)| payload.contains("\"ignored\":true"))
    );

    for (path, expected) in [
        ("/api/inbox/missing/close", StatusCode::NOT_FOUND),
        ("/api/inbox/still-queued/ignore", StatusCode::NOT_FOUND),
        ("/api/inbox/review-closed/close", StatusCode::NOT_FOUND),
        ("/api/inbox/review-closed/ignore", StatusCode::NOT_FOUND),
    ] {
        let (status, body) = send(app.clone(), post(path)).await;
        assert_eq!(status, expected, "{path}");
        assert_eq!(body["error"], "inbox_not_found");
    }

    let (_, page) = send(app, Request::get("/api/inbox").body(Body::empty()).unwrap()).await;
    assert_eq!(page["items"].as_array().expect("items").len(), 0);
}

#[tokio::test]
async fn ignore_raises_the_next_gates_penalty_by_15() {
    let (_temp, pool) = database().await;
    let gate = gate(
        &pool,
        NotificationPolicyConfig {
            threshold: u32::MAX,
            ..NotificationPolicyConfig::default()
        },
    )
    .await;
    let repository = SqliteNoticeRepository::new(pool.clone());
    offer(&gate, "topic/a", 1, "first", 12 * HOUR).await;
    assert_eq!(topic_state(&pool).await, (35, 0));

    let intent_id = sqlx::query_scalar::<_, String>(
        "SELECT intent_id FROM notice_intents WHERE state = 'inbox'",
    )
    .fetch_one(&pool)
    .await
    .expect("inbox intent");
    repository
        .resolve_inbox_intent(&intent_id, InboxAction::Ignore, 12 * HOUR + 1)
        .await
        .expect("ignore");
    offer(&gate, "topic/b", 2, "second", 12 * HOUR + 2).await;
    assert_eq!(
        topic_state(&pool).await,
        (55, 1),
        "the second signal adds delta - 15"
    );

    repository
        .resolve_inbox_intent(&intent_id, InboxAction::Ignore, 12 * HOUR + 3)
        .await
        .expect("ignore again is idempotent");
    assert_eq!(
        repository
            .resolve_inbox_intent("missing", InboxAction::Close, 0)
            .await
            .expect_err("unknown intent"),
        StorageError::NotFound {
            entity: "notice inbox intent".to_string(),
            id: "missing".to_string(),
        }
    );
}

#[tokio::test]
async fn production_router_serves_the_inbox_routes() {
    let dir = TempDir::new().expect("temporary directory");
    let config = Config::new(dir.path());
    let (mut composition, _publisher) = build_persistent(&config)
        .await
        .expect("persistent composition boots");
    let router = composition
        .service()
        .expect("persistent composition wires the service lifecycle")
        .router()
        .clone();

    let (status, page) = send(
        router.clone(),
        Request::get("/api/inbox").body(Body::empty()).unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(page, json!({"items": [], "next": null}));

    let (status, body) = send(router.clone(), post("/api/inbox/none/close")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"], "inbox_not_found");

    let (_, schema) = send(
        router,
        Request::get("/api/schema/tasks")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(
        schema["schema"]["properties"]["intent_id"]["pattern"],
        "^notice-intent-[0-9a-f]{64}$"
    );
    assert!(schema["schema"]["$defs"]["inbox_page"].is_object());
}
