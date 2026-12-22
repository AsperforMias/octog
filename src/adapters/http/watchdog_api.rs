// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Axum SSE boundary for runtime Task watchdog events.

use std::convert::Infallible;

use axum::Router;
use axum::extract::State;
use axum::response::sse::{Event, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use futures_util::StreamExt;
use futures_util::stream::Stream;
use tokio::sync::broadcast;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tokio_util::sync::CancellationToken;

/// A sanitized event sent to SSE clients.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskWatchdogEvent {
    task_id: String,
    event_type: &'static str,
}

impl TaskWatchdogEvent {
    /// Creates a timeout event for one Task.
    pub fn timeout(task_id: impl Into<String>) -> Self {
        Self {
            task_id: task_id.into(),
            event_type: "task_timeout",
        }
    }

    /// Stable SSE event type.
    pub fn event_type(&self) -> &'static str {
        self.event_type
    }

    /// Task identity.
    pub fn task_id(&self) -> &str {
        &self.task_id
    }
}

/// A channel from which the HTTP boundary streams watchdog events.
#[derive(Clone)]
pub struct TaskWatchdogEventTx {
    sender: mpsc::Sender<TaskWatchdogEvent>,
}

impl TaskWatchdogEventTx {
    /// Creates one event channel and its SSE stream.
    pub fn channel() -> (Self, TaskWatchdogEventStream) {
        let (sender, receiver) = mpsc::channel(16);
        (
            Self { sender },
            TaskWatchdogEventStream {
                stream: ReceiverStream::new(receiver),
            },
        )
    }

    /// Sends one event in order.
    pub async fn send(&self, event: TaskWatchdogEvent) -> bool {
        self.sender.send(event).await.is_ok()
    }
}

/// Ordered stream of watchdog events.
pub struct TaskWatchdogEventStream {
    stream: ReceiverStream<TaskWatchdogEvent>,
}

/// Fan-out of watchdog events to any number of SSE subscribers.
///
/// The Phase 6 channel is single-consumer, which cannot serve one stream per connection, so the
/// production route subscribes each connection to this feed instead.
#[derive(Clone, Debug)]
pub struct TaskWatchdogFeed {
    sender: broadcast::Sender<TaskWatchdogEvent>,
}

impl TaskWatchdogFeed {
    /// Creates a feed that buffers up to `capacity` events per subscriber.
    pub fn new(capacity: usize) -> Self {
        Self {
            sender: broadcast::channel(capacity).0,
        }
    }

    /// Publishes one event to every connected subscriber, in publication order.
    pub fn publish(&self, event: TaskWatchdogEvent) {
        let _ = self.sender.send(event);
    }

    /// Number of currently connected subscribers.
    pub fn subscriber_count(&self) -> usize {
        self.sender.receiver_count()
    }
}

/// Creates the Task Watchdog SSE route.
///
/// The stream ends when `shutdown` fires, so graceful shutdown is never held open by an idle
/// subscriber; dropping the response releases the subscriber.
pub fn watchdog_router(feed: TaskWatchdogFeed, shutdown: CancellationToken) -> Router {
    Router::new()
        .route("/api/watchdog/events", get(events))
        .with_state((feed, shutdown))
}

async fn events(State((feed, shutdown)): State<(TaskWatchdogFeed, CancellationToken)>) -> Response {
    let receiver = feed.sender.subscribe();
    let stream = futures_util::stream::unfold(
        (receiver, shutdown),
        |(mut receiver, shutdown)| async move {
            loop {
                tokio::select! {
                    _ = shutdown.cancelled() => return None,
                    event = receiver.recv() => match event {
                        Ok(event) => {
                            return Some((
                                Ok::<_, Infallible>(sse_event(event)),
                                (receiver, shutdown),
                            ));
                        }
                        // A slow subscriber loses the oldest events but keeps its position;
                        // the stream itself stays ordered.
                        Err(broadcast::error::RecvError::Lagged(dropped)) => {
                            tracing::debug!(dropped, "slow watchdog subscriber skipped events");
                        }
                        Err(broadcast::error::RecvError::Closed) => return None,
                    },
                }
            }
        },
    );
    Sse::new(stream)
        .keep_alive(axum::response::sse::KeepAlive::default())
        .into_response()
}

fn sse_event(event: TaskWatchdogEvent) -> Event {
    Event::default()
        .event(event.event_type())
        .data(event.task_id())
}

impl TaskWatchdogEventStream {
    /// Builds the Axum SSE response. Dropping the response cancels the source receiver.
    pub fn into_response(
        self,
    ) -> Sse<impl Stream<Item = Result<Event, Infallible>> + Send + 'static> {
        Sse::new(self.stream.map(|event| Ok(sse_event(event))))
    }

    /// Returns the ordered receiving channel, for protocol adapter tests.
    pub fn into_inner_for_test(self) -> tokio::sync::mpsc::Receiver<TaskWatchdogEvent> {
        self.stream.into_inner()
    }
}

/// Runs a task until cancellation and returns its clean-stop result.
pub async fn run_until_cancelled<F>(future: F, cancellation: CancellationToken) -> bool
where
    F: std::future::Future<Output = ()>,
{
    tokio::select! {
        _ = cancellation.cancelled() => true,
        _ = future => false,
    }
}
