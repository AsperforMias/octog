// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Phase 3 runtime behavior (spec section 17.3).

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use octog::contracts::errors::{AgentError, ToolError};
use octog::contracts::events::AgentEvent;
use octog::contracts::models::{EffortTier, SessionId, TaskId};
use octog::contracts::ports::{
    AgentSession, ExecutionEnginePort, SessionOptions, ToolCallRequest, ToolExecutor,
};
use octog::kernel::tool_registry::{
    InternalToolRegistry, InternalToolSpec, SideEffect, TrackScope,
};
use octog::runtime::background_track::{BackgroundTrack, TaskClass, TaskRunner, TaskSpec};
use octog::runtime::interactive_track::InteractiveTrack;
use tokio::sync::{Notify, mpsc};
use tokio_util::sync::CancellationToken;

#[derive(Clone)]
struct MockEngine {
    prompt_started: Arc<Notify>,
    release: Arc<Notify>,
}

#[derive(Clone)]
struct CancellableMockEngine {
    prompt_started: Arc<Notify>,
    cancel_seen: Arc<AtomicBool>,
    cancel_calls: Arc<AtomicUsize>,
}

#[async_trait]
impl ExecutionEnginePort for CancellableMockEngine {
    fn id(&self) -> &str {
        "mock:cancellable-engine"
    }

    async fn create_session(
        &self,
        _options: SessionOptions,
    ) -> Result<Box<dyn AgentSession>, AgentError> {
        Ok(Box::new(CancellableMockSession {
            prompt_started: Arc::clone(&self.prompt_started),
            cancel_seen: Arc::clone(&self.cancel_seen),
            cancel_calls: Arc::clone(&self.cancel_calls),
        }))
    }

    async fn health_check(&self) -> Result<(), AgentError> {
        Ok(())
    }
}

struct CancellableMockSession {
    prompt_started: Arc<Notify>,
    cancel_seen: Arc<AtomicBool>,
    cancel_calls: Arc<AtomicUsize>,
}

#[async_trait]
impl AgentSession for CancellableMockSession {
    fn session_id(&self) -> &str {
        "cancellable-session"
    }

    async fn prompt(
        &self,
        input: String,
        event_tx: mpsc::Sender<AgentEvent>,
    ) -> Result<String, AgentError> {
        self.prompt_started.notify_one();
        while !self.cancel_seen.load(Ordering::SeqCst) {
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
        let _ = event_tx.send(AgentEvent::Completed).await;
        Ok(input)
    }

    async fn set_effort(&self, _tier: EffortTier) -> Result<(), AgentError> {
        Ok(())
    }

    async fn cancel(&self) -> Result<(), AgentError> {
        self.cancel_calls.fetch_add(1, Ordering::SeqCst);
        self.cancel_seen.store(true, Ordering::SeqCst);
        Ok(())
    }

    async fn close(&self) -> Result<(), AgentError> {
        Ok(())
    }
}

#[derive(Clone)]
struct PanickingMockEngine {
    prompt_started: Arc<Notify>,
}

#[async_trait]
impl ExecutionEnginePort for PanickingMockEngine {
    fn id(&self) -> &str {
        "mock:panicking-engine"
    }

    async fn create_session(
        &self,
        _options: SessionOptions,
    ) -> Result<Box<dyn AgentSession>, AgentError> {
        Ok(Box::new(PanickingMockSession {
            prompt_started: Arc::clone(&self.prompt_started),
        }))
    }

    async fn health_check(&self) -> Result<(), AgentError> {
        Ok(())
    }
}

struct PanickingMockSession {
    prompt_started: Arc<Notify>,
}

#[async_trait]
impl AgentSession for PanickingMockSession {
    fn session_id(&self) -> &str {
        "panicking-session"
    }

    async fn prompt(
        &self,
        _input: String,
        _event_tx: mpsc::Sender<AgentEvent>,
    ) -> Result<String, AgentError> {
        self.prompt_started.notify_one();
        panic!("engine turn failed");
    }

    async fn set_effort(&self, _tier: EffortTier) -> Result<(), AgentError> {
        Ok(())
    }

    async fn cancel(&self) -> Result<(), AgentError> {
        Ok(())
    }

    async fn close(&self) -> Result<(), AgentError> {
        Ok(())
    }
}

#[async_trait]
impl ExecutionEnginePort for MockEngine {
    fn id(&self) -> &str {
        "mock:engine"
    }

    async fn create_session(
        &self,
        _options: SessionOptions,
    ) -> Result<Box<dyn AgentSession>, AgentError> {
        Ok(Box::new(MockSession {
            prompt_started: Arc::clone(&self.prompt_started),
            release: Arc::clone(&self.release),
        }))
    }

    async fn health_check(&self) -> Result<(), AgentError> {
        Ok(())
    }
}

struct MockSession {
    prompt_started: Arc<Notify>,
    release: Arc<Notify>,
}

#[async_trait]
impl AgentSession for MockSession {
    fn session_id(&self) -> &str {
        "session"
    }

    async fn prompt(
        &self,
        input: String,
        event_tx: mpsc::Sender<AgentEvent>,
    ) -> Result<String, AgentError> {
        self.prompt_started.notify_one();
        if input == "cancel" {
            return Err(AgentError::Cancelled);
        }
        self.release.notified().await;
        let _ = event_tx.send(AgentEvent::Completed).await;
        Ok(input)
    }

    async fn set_effort(&self, _tier: EffortTier) -> Result<(), AgentError> {
        Ok(())
    }

    async fn cancel(&self) -> Result<(), AgentError> {
        Ok(())
    }

    async fn close(&self) -> Result<(), AgentError> {
        Ok(())
    }
}

#[derive(Clone)]
struct CountingTool {
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl ToolExecutor for CountingTool {
    async fn execute(
        &self,
        request: &ToolCallRequest,
    ) -> Result<octog::contracts::ports::ToolCallOutcome, ToolError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(octog::contracts::ports::ToolCallOutcome {
            ok: true,
            output_json: request.arguments_json.clone(),
        })
    }
}

#[derive(Clone)]
struct CountingRunner {
    concurrent: Arc<AtomicUsize>,
    started: Arc<Mutex<Vec<TaskId>>>,
    gate: Arc<AtomicBool>,
    panic_task_id: Option<TaskId>,
}

#[async_trait]
impl TaskRunner for CountingRunner {
    async fn run(&self, spec: TaskSpec, cancel: CancellationToken) -> Result<String, AgentError> {
        self.started
            .lock()
            .expect("runner state is not poisoned")
            .push(spec.task_id.clone());
        if self.panic_task_id.as_ref() == Some(&spec.task_id) {
            panic!("task runner failed");
        }
        if cancel.is_cancelled() {
            return Err(AgentError::Cancelled);
        }
        while !self.gate.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
        self.concurrent.fetch_sub(1, Ordering::SeqCst);
        Ok(spec.input)
    }
}

#[derive(Clone)]
struct ProbeRunner {
    concurrent: Arc<AtomicUsize>,
    peak: Arc<AtomicUsize>,
    started: Arc<AtomicUsize>,
    gate: Arc<AtomicBool>,
    panic_once: bool,
    panicked: Arc<AtomicBool>,
}

#[async_trait]
impl TaskRunner for ProbeRunner {
    async fn run(&self, spec: TaskSpec, _cancel: CancellationToken) -> Result<String, AgentError> {
        self.started.fetch_add(1, Ordering::SeqCst);
        let concurrent = self.concurrent.fetch_add(1, Ordering::SeqCst) + 1;
        self.peak.fetch_max(concurrent, Ordering::SeqCst);
        if self.panic_once && !self.panicked.swap(true, Ordering::SeqCst) {
            self.concurrent.fetch_sub(1, Ordering::SeqCst);
            panic!("task runner failed");
        }
        while !self.gate.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
        self.concurrent.fetch_sub(1, Ordering::SeqCst);
        Ok(spec.input)
    }
}

fn probe_runner(gate: Arc<AtomicBool>, panic_once: bool) -> ProbeRunner {
    ProbeRunner {
        concurrent: Arc::new(AtomicUsize::new(0)),
        peak: Arc::new(AtomicUsize::new(0)),
        started: Arc::new(AtomicUsize::new(0)),
        gate,
        panic_once,
        panicked: Arc::new(AtomicBool::new(false)),
    }
}

fn tool_registry() -> InternalToolRegistry {
    let mut registry = InternalToolRegistry::new();
    registry
        .register(InternalToolSpec {
            name: "chat.read".to_string(),
            description: "Read from chat".to_string(),
            track_scope: TrackScope::ChatOnly,
            permission_level: octog::contracts::permissions::PermissionLevel::AutoAllow,
            side_effect: SideEffect::None,
            required_scopes: BTreeSet::new(),
        })
        .expect("chat tool is valid");
    registry
        .register(InternalToolSpec {
            name: "task.write".to_string(),
            description: "Write from task".to_string(),
            track_scope: TrackScope::TaskOnly,
            permission_level: octog::contracts::permissions::PermissionLevel::AutoAllow,
            side_effect: SideEffect::Potential,
            required_scopes: BTreeSet::new(),
        })
        .expect("task tool is valid");
    registry
}

#[tokio::test]
async fn chat_same_session_refuses_second_prompt_without_queueing() {
    let engine = MockEngine {
        prompt_started: Arc::new(Notify::new()),
        release: Arc::new(Notify::new()),
    };
    let chat = InteractiveTrack::new(
        Arc::new(engine.clone()),
        ".".into(),
        tool_registry(),
        Arc::new(CountingTool {
            calls: Arc::new(AtomicUsize::new(0)),
        }),
    );
    let session = SessionId::new("session-1");
    let first = chat
        .prompt(session.clone(), "first".into())
        .await
        .expect("first prompt starts");
    engine.prompt_started.notified().await;

    let second = chat.prompt(session.clone(), "second".into()).await;
    assert!(matches!(second, Err(AgentError::SessionBusy { .. })));

    engine.release.notify_one();
    assert_eq!(
        first.result().await.expect("first prompt succeeds"),
        "first"
    );

    let second = chat
        .prompt(session.clone(), "second".into())
        .await
        .expect("second prompt starts after first");
    engine.release.notify_one();
    assert_eq!(
        second.result().await.expect("second prompt succeeds"),
        "second"
    );
}

#[tokio::test]
async fn chat_different_sessions_run_concurrently() {
    let engine = MockEngine {
        prompt_started: Arc::new(Notify::new()),
        release: Arc::new(Notify::new()),
    };
    let chat = InteractiveTrack::new(
        Arc::new(engine.clone()),
        ".".into(),
        tool_registry(),
        Arc::new(CountingTool {
            calls: Arc::new(AtomicUsize::new(0)),
        }),
    );
    let first = chat
        .prompt(SessionId::new("a"), "a".into())
        .await
        .expect("first session starts");
    let second = chat
        .prompt(SessionId::new("b"), "b".into())
        .await
        .expect("second session starts");
    engine.prompt_started.notified().await;
    engine.prompt_started.notified().await;

    engine.release.notify_one();
    engine.release.notify_one();
    assert_eq!(first.result().await.expect("first session succeeds"), "a");
    assert_eq!(second.result().await.expect("second session succeeds"), "b");
}

#[tokio::test]
async fn chat_write_tool_is_rejected_at_execution_layer() {
    let calls = Arc::new(AtomicUsize::new(0));
    let chat = InteractiveTrack::new(
        Arc::new(MockEngine {
            prompt_started: Arc::new(Notify::new()),
            release: Arc::new(Notify::new()),
        }),
        ".".into(),
        tool_registry(),
        Arc::new(CountingTool {
            calls: Arc::clone(&calls),
        }),
    );
    let request = ToolCallRequest {
        call_id: "call-1".into(),
        normalized_name: "task.write".into(),
        arguments_json: "{}".into(),
    };
    let error = chat
        .execute_tool(&request)
        .await
        .expect_err("write tool is denied");
    assert!(matches!(error, AgentError::Permission(_)));
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn chat_read_tool_reaches_executor() {
    let calls = Arc::new(AtomicUsize::new(0));
    let chat = InteractiveTrack::new(
        Arc::new(MockEngine {
            prompt_started: Arc::new(Notify::new()),
            release: Arc::new(Notify::new()),
        }),
        ".".into(),
        tool_registry(),
        Arc::new(CountingTool {
            calls: Arc::clone(&calls),
        }),
    );
    let request = ToolCallRequest {
        call_id: "call-1".into(),
        normalized_name: "chat.read".into(),
        arguments_json: "{}".into(),
    };
    chat.execute_tool(&request)
        .await
        .expect("chat tool executes");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

fn task(task_id: &str, class: TaskClass, resource: &str) -> TaskSpec {
    TaskSpec {
        task_id: TaskId::new(task_id),
        class,
        resource_keys: BTreeSet::from([resource.to_string()]),
        input: task_id.to_string(),
    }
}

fn task_without_resources(task_id: &str, class: TaskClass) -> TaskSpec {
    TaskSpec {
        task_id: TaskId::new(task_id),
        class,
        resource_keys: BTreeSet::new(),
        input: task_id.to_string(),
    }
}

#[tokio::test]
async fn background_track_uses_class_limits_and_conflict_skipping() {
    let runner = CountingRunner {
        concurrent: Arc::new(AtomicUsize::new(0)),
        started: Arc::new(Mutex::new(Vec::new())),
        gate: Arc::new(AtomicBool::new(false)),
        panic_task_id: None,
    };
    let track =
        BackgroundTrack::with_limits(Arc::new(runner.clone()), 1, 1, 1).expect("valid limits");
    let first = track
        .submit(task("fast-1", TaskClass::Express, "a"))
        .expect("first task queues");
    let conflicting = track
        .submit(task("fast-2", TaskClass::Express, "a"))
        .expect("conflicting task queues");
    let nonconflicting = track
        .submit(task("fast-3", TaskClass::Express, "b"))
        .expect("nonconflicting task queues");

    let track_for_wait = track.clone();
    let waiter = tokio::spawn(async move {
        track_for_wait
            .run_until_idle(CancellationToken::new())
            .await;
    });
    tokio::time::sleep(Duration::from_millis(10)).await;
    runner.gate.store(true, Ordering::SeqCst);

    assert_eq!(
        first.result().await.expect("first task succeeds").as_str(),
        "fast-1"
    );
    assert_eq!(
        nonconflicting
            .result()
            .await
            .expect("third task succeeds")
            .as_str(),
        "fast-3"
    );
    assert_eq!(
        conflicting
            .result()
            .await
            .expect("conflicting task eventually runs")
            .as_str(),
        "fast-2"
    );
    waiter.await.expect("scheduler exits");
}

#[tokio::test]
async fn background_track_dispatch_reaches_task_runner() {
    let runner = CountingRunner {
        concurrent: Arc::new(AtomicUsize::new(0)),
        started: Arc::new(Mutex::new(Vec::new())),
        gate: Arc::new(AtomicBool::new(false)),
        panic_task_id: None,
    };
    let background_track = BackgroundTrack::new(Arc::new(runner.clone()));
    let chat = InteractiveTrack::new(
        Arc::new(MockEngine {
            prompt_started: Arc::new(Notify::new()),
            release: Arc::new(Notify::new()),
        }),
        ".".into(),
        tool_registry(),
        Arc::new(CountingTool {
            calls: Arc::new(AtomicUsize::new(0)),
        }),
    )
    .with_background_track(background_track.clone());
    let handle = chat
        .dispatch_task(task("task-1", TaskClass::Standard, "work"))
        .expect("task dispatches");

    let waiter = tokio::spawn(async move {
        background_track
            .run_until_idle(CancellationToken::new())
            .await;
    });
    runner.gate.store(true, Ordering::SeqCst);
    assert_eq!(
        handle
            .result()
            .await
            .expect("dispatched task runs")
            .as_str(),
        "task-1"
    );
    waiter.await.expect("scheduler exits");
    assert_eq!(
        runner
            .started
            .lock()
            .expect("runner state is not poisoned")
            .len(),
        1
    );
}

#[tokio::test]
async fn chat_cancellation_returns_prompt_result() {
    let engine = MockEngine {
        prompt_started: Arc::new(Notify::new()),
        release: Arc::new(Notify::new()),
    };
    let chat = InteractiveTrack::new(
        Arc::new(engine.clone()),
        ".".into(),
        tool_registry(),
        Arc::new(CountingTool {
            calls: Arc::new(AtomicUsize::new(0)),
        }),
    );
    let mut prompt = chat
        .prompt(SessionId::new("session"), "first".into())
        .await
        .expect("prompt starts");
    engine.prompt_started.notified().await;
    prompt.cancel();
    assert!(matches!(prompt.wait().await, Err(AgentError::Cancelled)));
    engine.release.notify_one();
    let _ = prompt.result().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn chat_cancellation_cancels_the_engine_turn_once() {
    let engine = CancellableMockEngine {
        prompt_started: Arc::new(Notify::new()),
        cancel_seen: Arc::new(AtomicBool::new(false)),
        cancel_calls: Arc::new(AtomicUsize::new(0)),
    };
    let chat = InteractiveTrack::new(
        Arc::new(engine.clone()),
        ".".into(),
        tool_registry(),
        Arc::new(CountingTool {
            calls: Arc::new(AtomicUsize::new(0)),
        }),
    );
    let session = SessionId::new("cancellable");
    let mut prompt = chat
        .prompt(session.clone(), "first".into())
        .await
        .expect("prompt starts");
    engine.prompt_started.notified().await;

    prompt.cancel();
    tokio::time::timeout(Duration::from_secs(1), async {
        while !engine.cancel_seen.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("engine cancellation is observed");
    assert!(matches!(prompt.wait().await, Err(AgentError::Cancelled)));
    let _ = prompt.result().await;
    assert_eq!(
        engine.cancel_calls.load(Ordering::SeqCst),
        1,
        "engine cancel call count"
    );

    let second = chat
        .prompt(session.clone(), "second".into())
        .await
        .expect("new prompt starts after cancellation");
    engine.prompt_started.notified().await;
    engine.cancel_seen.store(true, Ordering::SeqCst);
    assert_eq!(
        second.result().await.expect("new prompt succeeds"),
        "second"
    );

    let mut stale_cancel = chat
        .prompt(session.clone(), "stale".into())
        .await
        .expect("stale prompt starts");
    engine.prompt_started.notified().await;
    engine.cancel_seen.store(true, Ordering::SeqCst);
    assert_eq!(
        stale_cancel.wait().await.expect("stale prompt succeeds"),
        "stale"
    );
    stale_cancel.cancel();
    assert_eq!(
        engine.cancel_calls.load(Ordering::SeqCst),
        1,
        "caller cancellation must not call engine cancel after the turn has completed"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn chat_panicking_turn_releases_the_session_for_the_next_prompt() {
    let engine = PanickingMockEngine {
        prompt_started: Arc::new(Notify::new()),
    };
    let chat = InteractiveTrack::new(
        Arc::new(engine.clone()),
        ".".into(),
        tool_registry(),
        Arc::new(CountingTool {
            calls: Arc::new(AtomicUsize::new(0)),
        }),
    );
    let session = SessionId::new("panicking");
    let first = chat
        .prompt(session.clone(), "first".into())
        .await
        .expect("first prompt starts");
    engine.prompt_started.notified().await;
    assert!(matches!(
        first.result().await,
        Err(AgentError::EngineUnavailable { .. })
    ));

    let second = tokio::time::timeout(
        Duration::from_secs(1),
        chat.prompt(session, "second".into()),
    )
    .await
    .expect("second prompt is not stranded");
    assert!(
        !matches!(second, Err(AgentError::SessionBusy { .. })),
        "second prompt must not be SessionBusy"
    );
    engine.prompt_started.notified().await;
}

#[tokio::test]
async fn background_track_cancellation_removes_task_from_scheduler() {
    let runner = CountingRunner {
        concurrent: Arc::new(AtomicUsize::new(0)),
        started: Arc::new(Mutex::new(Vec::new())),
        gate: Arc::new(AtomicBool::new(false)),
        panic_task_id: None,
    };
    let track = BackgroundTrack::new(Arc::new(runner.clone()));
    let first = track
        .submit(task("task-1", TaskClass::Batch, "resource"))
        .expect("task queues");
    first.cancel();

    let waiter = tokio::spawn(async move {
        track.run_until_idle(CancellationToken::new()).await;
    });
    assert!(matches!(first.result().await, Err(AgentError::Cancelled)));
    waiter.await.expect("scheduler exits");
    assert!(
        runner
            .started
            .lock()
            .expect("runner state is not poisoned")
            .is_empty()
    );
}

#[tokio::test]
async fn background_track_conflict_does_not_starve_later_work() {
    let runner = CountingRunner {
        concurrent: Arc::new(AtomicUsize::new(0)),
        started: Arc::new(Mutex::new(Vec::new())),
        gate: Arc::new(AtomicBool::new(false)),
        panic_task_id: None,
    };
    let track =
        BackgroundTrack::with_limits(Arc::new(runner.clone()), 1, 1, 1).expect("valid limits");
    let blocking = track
        .submit(task("blocker", TaskClass::Express, "resource"))
        .expect("blocking task queues");
    let skipped = track
        .submit(task("conflict", TaskClass::Express, "resource"))
        .expect("conflicting task queues");
    let next = track
        .submit(task("next", TaskClass::Express, "other"))
        .expect("nonconflicting task queues");

    tokio::time::sleep(Duration::from_millis(2)).await;
    runner.gate.store(true, Ordering::SeqCst);
    assert_eq!(
        next.result()
            .await
            .expect("later nonconflicting task runs")
            .as_str(),
        "next"
    );
    assert_eq!(
        blocking
            .result()
            .await
            .expect("blocking task runs")
            .as_str(),
        "blocker"
    );
    assert_eq!(
        skipped
            .result()
            .await
            .expect("skipped task eventually runs")
            .as_str(),
        "conflict"
    );

    let waiter = tokio::spawn(async move {
        track.run_until_idle(CancellationToken::new()).await;
    });
    waiter.await.expect("scheduler exits");
}

#[tokio::test]
async fn background_track_cancelled_queued_task_wakes_scheduler() {
    let runner = CountingRunner {
        concurrent: Arc::new(AtomicUsize::new(0)),
        started: Arc::new(Mutex::new(Vec::new())),
        gate: Arc::new(AtomicBool::new(false)),
        panic_task_id: None,
    };
    let track =
        BackgroundTrack::with_limits(Arc::new(runner.clone()), 1, 1, 1).expect("valid limits");
    let holder = track
        .submit(task("holder", TaskClass::Express, "resource"))
        .expect("holder queues");
    let victim = track
        .submit(task("victim", TaskClass::Express, "resource"))
        .expect("victim queues");

    tokio::time::sleep(Duration::from_millis(2)).await;
    victim.cancel();
    tokio::time::timeout(Duration::from_secs(1), victim.result())
        .await
        .expect("cancelled queued task resolves promptly")
        .expect_err("cancelled queued task is cancelled");

    runner.gate.store(true, Ordering::SeqCst);
    assert_eq!(holder.result().await.expect("holder succeeds"), "holder");
    let waiter = tokio::spawn(async move {
        track.run_until_idle(CancellationToken::new()).await;
    });
    waiter.await.expect("scheduler exits");
}

#[tokio::test]
async fn background_track_clone_drop_does_not_stop_scheduler() {
    let runner = CountingRunner {
        concurrent: Arc::new(AtomicUsize::new(0)),
        started: Arc::new(Mutex::new(Vec::new())),
        gate: Arc::new(AtomicBool::new(false)),
        panic_task_id: None,
    };
    let track = BackgroundTrack::new(Arc::new(runner.clone()));
    drop(track.clone());

    let handle = track
        .submit(task("after-clone-drop", TaskClass::Express, "resource"))
        .expect("original track still accepts work");
    runner.gate.store(true, Ordering::SeqCst);
    assert_eq!(
        handle.result().await.expect("task runs after clone drop"),
        "after-clone-drop"
    );

    let waiter = tokio::spawn(async move {
        track.run_until_idle(CancellationToken::new()).await;
    });
    waiter.await.expect("scheduler exits");
}

#[tokio::test]
async fn background_track_run_until_idle_waits_for_running_task() {
    let runner = CountingRunner {
        concurrent: Arc::new(AtomicUsize::new(0)),
        started: Arc::new(Mutex::new(Vec::new())),
        gate: Arc::new(AtomicBool::new(false)),
        panic_task_id: None,
    };
    let track = BackgroundTrack::new(Arc::new(runner.clone()));
    let handle = track
        .submit(task("running", TaskClass::Express, "resource"))
        .expect("running task queues");

    let waiter = tokio::spawn(async move {
        track.run_until_idle(CancellationToken::new()).await;
    });
    tokio::time::sleep(Duration::from_millis(5)).await;
    runner.gate.store(true, Ordering::SeqCst);
    assert_eq!(
        handle.result().await.expect("running task succeeds"),
        "running"
    );
    waiter.await.expect("scheduler exits after work");
}

#[tokio::test]
async fn background_track_shutdown_propagates_cooperatively() {
    let shutdown = CancellationToken::new();
    let finished = Arc::new(AtomicBool::new(false));
    let track = BackgroundTrack::new(Arc::new(CooperativeRunner {
        finished: Arc::clone(&finished),
    }));
    let handle = track
        .submit(task("cooperative", TaskClass::Express, "resource"))
        .expect("cooperative task queues");
    let run_shutdown = shutdown.clone();
    let waiter = tokio::spawn(async move {
        track.run_until_idle(run_shutdown).await;
    });
    tokio::time::sleep(Duration::from_millis(5)).await;
    shutdown.cancel();

    let handle_result = tokio::time::timeout(Duration::from_secs(1), handle.result())
        .await
        .expect("cancelled running task resolves promptly");
    assert!(matches!(handle_result, Err(AgentError::Cancelled)));
    assert!(
        finished.load(Ordering::SeqCst),
        "runner reaches its final statement before run_until_idle returns"
    );
    tokio::time::timeout(Duration::from_secs(1), waiter)
        .await
        .expect("run_until_idle exits promptly")
        .expect("run_until_idle waits for runner");
}

#[tokio::test]
async fn run_until_idle_waits_for_running_task_without_resources() {
    let runner = CountingRunner {
        concurrent: Arc::new(AtomicUsize::new(0)),
        started: Arc::new(Mutex::new(Vec::new())),
        gate: Arc::new(AtomicBool::new(false)),
        panic_task_id: None,
    };
    let track = BackgroundTrack::new(Arc::new(runner.clone()));
    let handle = track
        .submit(task_without_resources("unclaimed", TaskClass::Express))
        .expect("task without resources queues");

    let waiter = tokio::spawn(async move {
        track.run_until_idle(CancellationToken::new()).await;
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        !waiter.is_finished(),
        "run_until_idle must wait for the running task"
    );

    runner.gate.store(true, Ordering::SeqCst);
    assert_eq!(
        handle.result().await.expect("running task succeeds"),
        "unclaimed"
    );
    waiter.await.expect("run_until_idle waits for runner");
}

#[tokio::test(flavor = "multi_thread")]
async fn dropping_last_track_handle_does_not_abort_running_task() {
    let finished = Arc::new(AtomicBool::new(false));
    let runner_finished = Arc::clone(&finished);
    let runner = GatedRunner {
        finished: runner_finished,
        release: None,
    };
    let track = BackgroundTrack::new(Arc::new(runner));
    let handle = track
        .submit(task_without_resources("kept-alive", TaskClass::Express))
        .expect("running task queues");
    tokio::time::sleep(Duration::from_millis(20)).await;
    let result = tokio::spawn(async move {
        assert_eq!(
            handle
                .result()
                .await
                .expect("running task reaches its result"),
            "kept-alive"
        );
    });

    drop(track);
    tokio::time::sleep(Duration::from_millis(20)).await;
    tokio::time::timeout(Duration::from_secs(1), result)
        .await
        .expect("running task completes after track drop")
        .expect("result waiter completes");
    assert!(
        finished.load(Ordering::SeqCst),
        "runner reaches its final statement"
    );
}

#[tokio::test]
async fn closing_command_channel_does_not_busy_spin_away_running_task() {
    let finished = Arc::new(AtomicBool::new(false));
    let release = Arc::new(Notify::new());
    let runner = GatedRunner {
        finished: Arc::clone(&finished),
        release: Some(Arc::clone(&release)),
    };
    let track = BackgroundTrack::new(Arc::new(runner));
    let handle = track
        .submit(task_without_resources("channel-closed", TaskClass::Express))
        .expect("running task queues");
    tokio::time::sleep(Duration::from_millis(20)).await;
    let result = tokio::spawn(async move {
        assert_eq!(
            handle
                .result()
                .await
                .expect("running task reaches its result"),
            "channel-closed"
        );
    });

    drop(track);
    tokio::time::sleep(Duration::from_millis(20)).await;
    release.notify_one();
    tokio::time::timeout(Duration::from_secs(1), result)
        .await
        .expect("running task completes after command channel closes")
        .expect("result waiter completes");
    assert!(
        finished.load(Ordering::SeqCst),
        "runner reaches its final statement"
    );
}

#[tokio::test]
async fn stopping_does_not_launch_ready_queued_task() {
    let runner = CountingRunner {
        concurrent: Arc::new(AtomicUsize::new(0)),
        started: Arc::new(Mutex::new(Vec::new())),
        gate: Arc::new(AtomicBool::new(false)),
        panic_task_id: None,
    };
    let track =
        BackgroundTrack::with_limits(Arc::new(runner.clone()), 1, 1, 1).expect("valid limits");
    let ready = track
        .submit(task_without_resources(
            "ready-when-stopped",
            TaskClass::Express,
        ))
        .expect("ready task queues");

    drop(track);
    runner.gate.store(true, Ordering::SeqCst);
    assert!(
        matches!(ready.result().await, Err(AgentError::Cancelled)),
        "queued task must not start after Stop"
    );
    assert!(
        !runner
            .started
            .lock()
            .expect("runner state is not poisoned")
            .contains(&TaskId::new("ready-when-stopped")),
        "ready queued task runner must not run after Stop"
    );
}

#[tokio::test]
async fn task_runner_panic_releases_resources_and_returns_error() {
    let gate = Arc::new(AtomicBool::new(false));
    let runner = probe_runner(Arc::clone(&gate), true);
    let track =
        BackgroundTrack::with_limits(Arc::new(runner.clone()), 1, 1, 1).expect("valid limits");
    let panicking = track
        .submit(task("panicking", TaskClass::Express, "resource"))
        .expect("panicking task queues");

    tokio::time::timeout(Duration::from_secs(1), panicking.result())
        .await
        .expect("panic cleanup completes promptly")
        .expect_err("task runner panic is reported as an error");

    let follower = track
        .submit(task("panicking", TaskClass::Express, "resource"))
        .expect("follower queues after panic cleanup");
    runner.gate.store(true, Ordering::SeqCst);
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(1), follower.result())
            .await
            .expect("follower cleanup completes promptly")
            .expect("follower can acquire resources"),
        "panicking"
    );

    let waiter = tokio::spawn(async move {
        track.run_until_idle(CancellationToken::new()).await;
    });
    tokio::time::timeout(Duration::from_secs(1), waiter)
        .await
        .expect("scheduler exits promptly after panic recovery")
        .expect("scheduler exits without a panic");
    assert_eq!(
        runner.started.load(Ordering::SeqCst),
        2,
        "panic must not consume scheduler capacity"
    );
}

#[tokio::test]
async fn run_until_idle_stops_scheduler_after_work_drains() {
    let gate = Arc::new(AtomicBool::new(true));
    let runner = probe_runner(Arc::clone(&gate), false);
    let track =
        BackgroundTrack::with_limits(Arc::new(runner.clone()), 4, 1, 1).expect("valid limits");
    let handle = track
        .submit(task("drain", TaskClass::Express, "resource"))
        .expect("work is accepted before draining");

    tokio::time::timeout(
        Duration::from_secs(1),
        track.run_until_idle(CancellationToken::new()),
    )
    .await
    .expect("run_until_idle exits promptly");
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(1), handle.result())
            .await
            .expect("accepted work resolves promptly")
            .expect("accepted work succeeds"),
        "drain"
    );

    let result = track.submit(task("after-stop", TaskClass::Express, "resource"));
    assert!(
        result.is_err()
            || matches!(
                tokio::time::timeout(Duration::from_secs(1), result.unwrap().result()).await,
                Ok(Err(AgentError::Cancelled))
            ),
        "scheduler stopped by run_until_idle must reject or cancel later submission"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn run_until_idle_rejects_or_cancels_every_submit_after_stop() {
    for iteration in 0..64 {
        let gate = Arc::new(AtomicBool::new(true));
        let runner = probe_runner(Arc::clone(&gate), false);
        let track =
            BackgroundTrack::with_limits(Arc::new(runner.clone()), 1, 1, 1).expect("valid limits");
        tokio::time::timeout(
            Duration::from_secs(1),
            track.run_until_idle(CancellationToken::new()),
        )
        .await
        .expect("run_until_idle exits promptly");

        let submission = track.submit(task_without_resources(
            &format!("after-stop-{iteration}"),
            TaskClass::Express,
        ));
        if let Err(error) = submission {
            assert!(
                matches!(error, AgentError::EngineUnavailable { .. }),
                "failed post-stop submission must be rejected by a closed channel"
            );
        } else {
            let result = tokio::time::timeout(Duration::from_secs(1), submission.unwrap().result())
                .await
                .expect("accepted post-stop submission resolves promptly");
            assert!(
                matches!(result, Err(AgentError::Cancelled)),
                "accepted post-stop submission must resolve Cancelled, got {result:?}"
            );
        }
    }
}

#[tokio::test]
async fn background_track_remains_usable_after_idle() {
    let gate = Arc::new(AtomicBool::new(true));
    let runner = probe_runner(Arc::clone(&gate), false);
    let track = BackgroundTrack::new(Arc::new(runner));

    for _ in 0..5 {
        tokio::task::yield_now().await;
    }

    let first = track
        .submit(task("after-idle-1", TaskClass::Express, "resource"))
        .expect("track must remain alive through ordinary idle");
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(1), first.result())
            .await
            .expect("first post-idle task completes")
            .expect("first post-idle task succeeds"),
        "after-idle-1"
    );

    for _ in 0..5 {
        tokio::task::yield_now().await;
    }

    let second = track
        .submit(task("after-idle-2", TaskClass::Express, "resource"))
        .expect("track must accept later work after idle");
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(1), second.result())
            .await
            .expect("second post-idle task completes")
            .expect("second post-idle task succeeds"),
        "after-idle-2"
    );
}

#[tokio::test]
async fn run_until_idle_observes_submission_before_scheduler_poll() {
    let gate = Arc::new(AtomicBool::new(true));
    let runner = probe_runner(Arc::clone(&gate), false);
    let track =
        BackgroundTrack::with_limits(Arc::new(runner.clone()), 4, 1, 1).expect("valid limits");
    let first = track
        .submit(task("submit-1", TaskClass::Express, "resource-1"))
        .expect("first submission is accepted");
    let second = track
        .submit(task("submit-2", TaskClass::Express, "resource-2"))
        .expect("second submission is accepted");

    tokio::time::timeout(
        Duration::from_secs(1),
        track.run_until_idle(CancellationToken::new()),
    )
    .await
    .expect("run_until_idle completes promptly");

    assert_eq!(
        tokio::time::timeout(Duration::from_secs(1), first.result())
            .await
            .expect("first accepted task resolves")
            .expect("first accepted task succeeds"),
        "submit-1"
    );
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(1), second.result())
            .await
            .expect("second accepted task resolves")
            .expect("second accepted task succeeds"),
        "submit-2"
    );
    assert_eq!(
        runner.started.load(Ordering::SeqCst),
        2,
        "run_until_idle must execute both accepted submissions"
    );
}

#[tokio::test]
async fn background_track_enforces_class_limit_within_one_launch_batch() {
    let gate = Arc::new(AtomicBool::new(false));
    let runner = probe_runner(Arc::clone(&gate), false);
    let track =
        BackgroundTrack::with_limits(Arc::new(runner.clone()), 4, 1, 1).expect("valid limits");
    let first = track
        .submit(task("heavy-1", TaskClass::Batch, "resource-1"))
        .expect("first heavy task queues");
    let second = track
        .submit(task("heavy-2", TaskClass::Batch, "resource-2"))
        .expect("second nonconflicting heavy task queues");

    for _ in 0..10 {
        tokio::task::yield_now().await;
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    assert_eq!(
        runner.peak.load(Ordering::SeqCst),
        1,
        "one launch batch must respect the class limit"
    );

    gate.store(true, Ordering::SeqCst);
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(1), first.result())
            .await
            .expect("first heavy task completes")
            .expect("first heavy task succeeds"),
        "heavy-1"
    );
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(1), second.result())
            .await
            .expect("second heavy task completes")
            .expect("second heavy task succeeds"),
        "heavy-2"
    );
}

#[tokio::test]
async fn background_track_enforces_resource_conflict_within_one_launch_batch() {
    let gate = Arc::new(AtomicBool::new(false));
    let runner = probe_runner(Arc::clone(&gate), false);
    let track =
        BackgroundTrack::with_limits(Arc::new(runner.clone()), 4, 1, 1).expect("valid limits");
    let first = track
        .submit(task("fast-1", TaskClass::Express, "shared"))
        .expect("first fast task queues");
    let second = track
        .submit(task("fast-2", TaskClass::Express, "shared"))
        .expect("second conflicting fast task queues");

    for _ in 0..10 {
        tokio::task::yield_now().await;
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    assert_eq!(
        runner.peak.load(Ordering::SeqCst),
        1,
        "one launch batch must respect resource occupancy"
    );

    gate.store(true, Ordering::SeqCst);
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(1), first.result())
            .await
            .expect("first fast task completes")
            .expect("first fast task succeeds"),
        "fast-1"
    );
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(1), second.result())
            .await
            .expect("second fast task completes")
            .expect("second fast task succeeds"),
        "fast-2"
    );
}

struct GatedRunner {
    finished: Arc<AtomicBool>,
    release: Option<Arc<Notify>>,
}

#[async_trait]
impl TaskRunner for GatedRunner {
    async fn run(&self, spec: TaskSpec, _cancel: CancellationToken) -> Result<String, AgentError> {
        if let Some(release) = &self.release {
            release.notified().await;
        } else {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let result = Ok(spec.input);
        self.finished.store(true, Ordering::SeqCst);
        result
    }
}

struct CooperativeRunner {
    finished: Arc<AtomicBool>,
}

#[async_trait]
impl TaskRunner for CooperativeRunner {
    async fn run(
        &self,
        _spec: TaskSpec,
        cancellation: CancellationToken,
    ) -> Result<String, AgentError> {
        cancellation.cancelled().await;
        self.finished.store(true, Ordering::SeqCst);
        Err(AgentError::Cancelled)
    }
}
