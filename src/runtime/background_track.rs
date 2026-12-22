// Copyright (c) 2026 octog Authors.
// SPDX-License-Identifier: Apache-2.0

//! Background Track queues and conflict-aware scheduling.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::Arc;

use async_trait::async_trait;
use tokio::sync::{Notify, mpsc, oneshot};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use crate::contracts::errors::AgentError;
use crate::contracts::models::TaskId;

/// Scheduling class of a Task.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TaskClass {
    /// Express: short-running Tasks.
    Express,
    /// Standard: workspace-mutating Tasks.
    Standard,
    /// Batch: long-running, resource-heavy Tasks.
    Batch,
}

impl TaskClass {
    /// Default concurrent execution limit for this class.
    pub const fn default_limit(self) -> usize {
        match self {
            Self::Express => 6,
            Self::Standard => 3,
            Self::Batch => 1,
        }
    }
}
/// One background Task submitted to the Background Track.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskSpec {
    /// Task identity.
    pub task_id: TaskId,
    /// Queue class.
    pub class: TaskClass,
    /// Resources that must not be used concurrently by two running Tasks.
    pub resource_keys: BTreeSet<String>,
    /// Input passed to the runner.
    pub input: String,
}

/// Executes one Task body.
#[async_trait]
pub trait TaskRunner: Send + Sync {
    /// Runs a Task while respecting cancellation.
    async fn run(
        &self,
        spec: TaskSpec,
        cancellation: CancellationToken,
    ) -> Result<String, AgentError>;
}

#[derive(Debug)]
struct QueuedTask {
    spec: TaskSpec,
    cancellation: CancellationToken,
    result: oneshot::Sender<Result<String, AgentError>>,
}

#[derive(Debug, Default)]
struct SchedulerState {
    queued: VecDeque<QueuedTask>,
    active: HashMap<TaskClass, usize>,
    resources: HashMap<String, TaskId>,
    task_ids: HashSet<TaskId>,
    pending_submissions: usize,
}

#[derive(Debug)]
enum SchedulerCommand {
    Submit { task: QueuedTask },
    Stop,
}

struct BackgroundTrackInner {
    commands: mpsc::UnboundedSender<SchedulerCommand>,
    notify: Arc<Notify>,
    state: Arc<std::sync::Mutex<SchedulerState>>,
    running: Arc<std::sync::Mutex<HashMap<TaskId, Arc<RunningTask>>>>,
    completion: Arc<Notify>,
    limits: Arc<HashMap<TaskClass, usize>>,
}

impl Drop for BackgroundTrackInner {
    fn drop(&mut self) {
        // Only the final clone drops this shared sender, so exactly one Stop wakes
        // the background scheduler when the public handle graph is gone.
        let _ = self.commands.send(SchedulerCommand::Stop);
        self.notify.notify_one();
    }
}

/// Handle to one submitted Task.
pub struct TaskHandle {
    result: oneshot::Receiver<Result<String, AgentError>>,
    cancellation: CancellationToken,
    notify: Arc<Notify>,
}

impl TaskHandle {
    /// Waits for the Task result.
    pub async fn result(self) -> Result<String, AgentError> {
        self.result
            .await
            .map_err(|_| AgentError::EngineUnavailable {
                reason: "task scheduler stopped without a result".to_string(),
            })?
    }

    /// Requests cancellation.
    pub fn cancel(&self) {
        self.cancellation.cancel();
        self.notify.notify_one();
    }

    /// Whether cancellation has been requested.
    pub fn is_cancelled(&self) -> bool {
        self.cancellation.is_cancelled()
    }
}

/// FIFO, conflict-aware Task scheduler with per-class concurrency limits.
#[derive(Clone)]
pub struct BackgroundTrack {
    inner: Arc<BackgroundTrackInner>,
}

#[derive(Debug)]
struct RunningTask {
    cancellation: CancellationToken,
}

struct RunningTaskGuard {
    tasks: Arc<std::sync::Mutex<HashMap<TaskId, Arc<RunningTask>>>>,
    task_id: TaskId,
    running_task: Arc<RunningTask>,
}

impl Drop for RunningTaskGuard {
    fn drop(&mut self) {
        let mut running_tasks = self.tasks.lock().expect("running task state is valid");
        if running_tasks
            .get(&self.task_id)
            .is_some_and(|current| Arc::ptr_eq(current, &self.running_task))
        {
            running_tasks.remove(&self.task_id);
        }
    }
}

impl BackgroundTrack {
    /// Creates a Background Track with the default limits 6 / 3 / 1.
    pub fn new(runner: Arc<dyn TaskRunner>) -> Self {
        Self::with_limits(
            runner,
            TaskClass::Express.default_limit(),
            TaskClass::Standard.default_limit(),
            TaskClass::Batch.default_limit(),
        )
        .expect("default task class limits are valid")
    }

    /// Creates a Background Track with explicit limits; zero limits are rejected.
    pub fn with_limits(
        runner: Arc<dyn TaskRunner>,
        fast: usize,
        workspace: usize,
        heavy: usize,
    ) -> Result<Self, AgentError> {
        if fast == 0 || workspace == 0 || heavy == 0 {
            return Err(AgentError::EngineUnavailable {
                reason: "task class limits must be greater than zero".to_string(),
            });
        }

        let (commands, command_rx) = mpsc::unbounded_channel();
        let notify = Arc::new(Notify::new());
        let state = Arc::new(std::sync::Mutex::new(SchedulerState::default()));
        let limits = Arc::new(HashMap::from([
            (TaskClass::Express, fast),
            (TaskClass::Standard, workspace),
            (TaskClass::Batch, heavy),
        ]));
        let running_tasks = Arc::new(std::sync::Mutex::new(HashMap::new()));
        let completion = Arc::new(Notify::new());
        let scheduler_limits = Arc::clone(&limits);
        tokio::spawn(run_scheduler(
            runner,
            (*scheduler_limits).clone(),
            command_rx,
            Arc::clone(&notify),
            Arc::clone(&state),
            Arc::clone(&running_tasks),
            Arc::clone(&completion),
        ));
        Ok(Self {
            inner: Arc::new(BackgroundTrackInner {
                commands,
                notify,
                state,
                running: running_tasks,
                completion,
                limits: Arc::clone(&limits),
            }),
        })
    }

    /// Enqueues a Task and returns a handle for its result.
    pub fn submit(&self, spec: TaskSpec) -> Result<TaskHandle, AgentError> {
        let (result, result_rx) = oneshot::channel();
        let cancellation = CancellationToken::new();
        let task = QueuedTask {
            spec,
            cancellation: cancellation.clone(),
            result,
        };
        {
            let mut scheduler = self.inner.state.lock().expect("scheduler state is valid");
            scheduler.pending_submissions = scheduler
                .pending_submissions
                .checked_add(1)
                .expect("pending submission count is within usize");
        }
        self.inner
            .commands
            .send(SchedulerCommand::Submit { task })
            .map_err(|_| {
                let mut scheduler = self.inner.state.lock().expect("scheduler state is valid");
                scheduler.pending_submissions = scheduler
                    .pending_submissions
                    .checked_sub(1)
                    .expect("failed Submit owns one pending submission");
                AgentError::EngineUnavailable {
                    reason: "task scheduler is stopped".to_string(),
                }
            })?;
        self.inner.notify.notify_one();
        Ok(TaskHandle {
            result: result_rx,
            cancellation,
            notify: Arc::clone(&self.inner.notify),
        })
    }

    /// Waits until all submitted work has completed, then stops the scheduler loop.
    ///
    /// Running tasks are not aborted: cancellation must be propagated by the
    /// TaskRunner. This keeps process cleanup cooperative and avoids silently
    /// killing a side effect before it can report its result.
    pub async fn run_until_idle(&self, shutdown: CancellationToken) {
        loop {
            let has_work = {
                let scheduler = self.inner.state.lock().expect("scheduler state is valid");
                let running = self
                    .inner
                    .running
                    .lock()
                    .expect("running task state is valid");
                if shutdown.is_cancelled() {
                    for task in &scheduler.queued {
                        task.cancellation.cancel();
                    }
                    for task in running.values() {
                        task.cancellation.cancel();
                    }
                    self.inner.notify.notify_one();
                }
                scheduler.pending_submissions > 0
                    || !scheduler.queued.is_empty()
                    || !scheduler.resources.is_empty()
                    || !running.is_empty()
            };

            if !has_work {
                let _ = self.inner.commands.send(SchedulerCommand::Stop);
                self.inner.notify.notify_one();
                return;
            }

            tokio::select! {
                _ = self.inner.completion.notified() => {}
                _ = tokio::time::sleep(std::time::Duration::from_millis(1)) => {}
            }
        }
    }

    /// Returns a sanitized queue view for runtime monitoring.
    pub fn queue_metrics(&self) -> crate::runtime::status_monitor::RuntimeQueue {
        crate::runtime::status_monitor::RuntimeQueue::new(Arc::new(BackgroundTrackQueueState {
            state: Arc::clone(&self.inner.state),
            running: Arc::clone(&self.inner.running),
            limits: Arc::clone(&self.inner.limits),
        }))
    }
}

#[derive(Debug)]
struct BackgroundTrackQueueState {
    state: Arc<std::sync::Mutex<SchedulerState>>,
    running: Arc<std::sync::Mutex<HashMap<TaskId, Arc<RunningTask>>>>,
    limits: Arc<HashMap<TaskClass, usize>>,
}

impl crate::runtime::status_monitor::RuntimeQueueState for BackgroundTrackQueueState {
    fn pending_submissions(&self) -> u64 {
        let scheduler = self.state.lock().expect("scheduler state is valid");
        scheduler.pending_submissions as u64
    }

    fn queued(&self) -> u64 {
        let scheduler = self.state.lock().expect("scheduler state is valid");
        scheduler.queued.len() as u64
    }

    fn running(&self) -> u64 {
        let running = self.running.lock().expect("running task state is valid");
        running.len() as u64
    }

    fn capacity(&self) -> [u64; 3] {
        let fast = self
            .limits
            .get(&TaskClass::Express)
            .copied()
            .unwrap_or_default();
        let workspace = self
            .limits
            .get(&TaskClass::Standard)
            .copied()
            .unwrap_or_default();
        let heavy = self
            .limits
            .get(&TaskClass::Batch)
            .copied()
            .unwrap_or_default();
        [fast as u64, workspace as u64, heavy as u64]
    }
}

async fn run_scheduler(
    runner: Arc<dyn TaskRunner>,
    limits: HashMap<TaskClass, usize>,
    mut command_rx: mpsc::UnboundedReceiver<SchedulerCommand>,
    notify: Arc<Notify>,
    state: Arc<std::sync::Mutex<SchedulerState>>,
    running_tasks: Arc<std::sync::Mutex<HashMap<TaskId, Arc<RunningTask>>>>,
    completion: Arc<Notify>,
) {
    let mut running: JoinSet<()> = JoinSet::new();
    let mut stopping = false;
    let mut command_open = true;

    loop {
        while let Ok(command) = command_rx.try_recv() {
            if handle_command(&state, command, stopping) {
                stopping = true;
                command_rx.close();
            }
        }

        drain_cancelled(&state);

        if !stopping {
            launch_ready(
                Arc::clone(&runner),
                &state,
                &notify,
                &mut running,
                &limits,
                Arc::clone(&running_tasks),
                Arc::clone(&completion),
            )
            .await;
        }

        if stopping {
            if running.is_empty() {
                let mut scheduler = state.lock().expect("scheduler state is valid");
                while let Some(task) = scheduler.queued.pop_front() {
                    scheduler.task_ids.remove(&task.spec.task_id);
                    let _ = task.result.send(Err(AgentError::Cancelled));
                }
                drop(scheduler);
                completion.notify_waiters();
                return;
            }

            tokio::select! {
                _ = running.join_next() => {}
                command = command_rx.recv(), if command_open => {
                    match command {
                        Some(command) => {
                            if handle_command(&state, command, true) {
                                command_rx.close();
                            }
                        }
                        None => {
                            command_open = false;
                        }
                    }
                }
                _ = notify.notified() => {}
            }
            continue;
        }

        if let Some(_completed) = running.try_join_next() {
            notify.notify_one();
            continue;
        }

        tokio::select! {
            command = command_rx.recv(), if command_open => {
                match command {
                    Some(command) => {
                        if handle_command(&state, command, stopping) {
                            stopping = true;
                            command_rx.close();
                        }
                    }
                    None => {
                        stopping = true;
                        command_open = false;
                        notify.notify_one();
                    }
                }
            }
            _ = notify.notified() => {}
        }
    }
}

fn drain_cancelled(state: &Arc<std::sync::Mutex<SchedulerState>>) {
    let mut scheduler = state.lock().expect("scheduler state is valid");
    let mut indexes = Vec::new();
    for (index, task) in scheduler.queued.iter().enumerate() {
        if task.cancellation.is_cancelled() {
            indexes.push(index);
        }
    }
    for index in indexes.into_iter().rev() {
        if let Some(task) = scheduler.queued.remove(index) {
            let _ = task.result.send(Err(AgentError::Cancelled));
            scheduler.task_ids.remove(&task.spec.task_id);
        }
    }
}

fn handle_command(
    state: &Arc<std::sync::Mutex<SchedulerState>>,
    command: SchedulerCommand,
    stopping: bool,
) -> bool {
    let mut scheduler = state.lock().expect("scheduler state is valid");
    match command {
        SchedulerCommand::Submit { task } => {
            scheduler.pending_submissions = scheduler
                .pending_submissions
                .checked_sub(1)
                .expect("every received Submit owns one pending submission");
            if stopping {
                let _ = task.result.send(Err(AgentError::Cancelled));
            } else if scheduler.task_ids.contains(&task.spec.task_id) {
                let _ = task.result.send(Err(AgentError::EngineUnavailable {
                    reason: format!("task {} is already queued or running", task.spec.task_id),
                }));
            } else {
                scheduler.task_ids.insert(task.spec.task_id.clone());
                scheduler.queued.push_back(task);
            }
        }
        SchedulerCommand::Stop => return true,
    }
    false
}

async fn launch_ready(
    runner: Arc<dyn TaskRunner>,
    state: &Arc<std::sync::Mutex<SchedulerState>>,
    notify: &Arc<Notify>,
    running: &mut JoinSet<()>,
    limits: &HashMap<TaskClass, usize>,
    running_tasks: Arc<std::sync::Mutex<HashMap<TaskId, Arc<RunningTask>>>>,
    completion: Arc<Notify>,
) {
    let mut scheduler = state.lock().expect("scheduler state is valid");
    let mut selected = Vec::new();
    let mut claimed_resources = HashSet::new();
    let mut selected_classes = HashMap::new();

    for (index, task) in scheduler.queued.iter().enumerate() {
        if task.cancellation.is_cancelled() {
            selected.push(index);
            continue;
        }

        let active = scheduler.active.get(&task.spec.class).copied().unwrap_or(0)
            + selected_classes.get(&task.spec.class).copied().unwrap_or(0);
        let limit = limits.get(&task.spec.class).copied().unwrap_or_default();
        let conflict = task.spec.resource_keys.iter().any(|resource| {
            scheduler.resources.contains_key(resource) || claimed_resources.contains(resource)
        });
        if active < limit && !conflict {
            selected.push(index);
            *selected_classes.entry(task.spec.class).or_insert(0) += 1;
            for resource in &task.spec.resource_keys {
                claimed_resources.insert(resource.clone());
            }
        }
    }

    for index in selected.into_iter().rev() {
        let Some(task) = scheduler.queued.remove(index) else {
            continue;
        };
        if task.cancellation.is_cancelled() {
            let _ = task.result.send(Err(AgentError::Cancelled));
            scheduler.task_ids.remove(&task.spec.task_id);
            notify.notify_one();
            continue;
        }

        *scheduler.active.entry(task.spec.class).or_insert(0) += 1;
        for resource in &task.spec.resource_keys {
            scheduler
                .resources
                .insert(resource.clone(), task.spec.task_id.clone());
        }

        let notify = Arc::clone(notify);
        let state = Arc::clone(state);
        let runner_for_task = Arc::clone(&runner);
        let spec = task.spec.clone();
        let cancellation = task.cancellation.clone();
        let completion = Arc::clone(&completion);
        let running_tasks_for_task = Arc::clone(&running_tasks);
        let running_task = Arc::new(RunningTask {
            cancellation: cancellation.clone(),
        });
        running_tasks_for_task
            .lock()
            .expect("running task state is valid")
            .insert(spec.task_id.clone(), Arc::clone(&running_task));
        let running_guard = RunningTaskGuard {
            tasks: Arc::clone(&running_tasks_for_task),
            task_id: spec.task_id.clone(),
            running_task,
        };
        running.spawn(async move {
            let _running_guard = running_guard;
            let turn_spec = spec.clone();
            let turn =
                tokio::spawn(async move { runner_for_task.run(turn_spec, cancellation).await });
            let result = match turn.await {
                Ok(result) => result,
                Err(join_error) if join_error.is_panic() => Err(AgentError::EngineUnavailable {
                    reason: "task runner panicked".to_string(),
                }),
                Err(_) => Err(AgentError::EngineUnavailable {
                    reason: "task runner stopped without a result".to_string(),
                }),
            };
            {
                let mut scheduler = state.lock().expect("scheduler state is valid");
                for resource in &spec.resource_keys {
                    scheduler.resources.remove(resource);
                }
                let active = scheduler.active.entry(spec.class).or_insert(0);
                *active = active
                    .checked_sub(1)
                    .expect("every launched task owns one active count");
                scheduler.task_ids.remove(&spec.task_id);
            }
            let _ = task.result.send(result);
            completion.notify_one();
            notify.notify_one();
        });
    }
}
#[cfg(test)]
mod running_guard_tests {
    use super::{RunningTask, RunningTaskGuard};
    use crate::contracts::models::TaskId;
    use std::collections::HashMap;
    use std::sync::Arc;
    use tokio_util::sync::CancellationToken;

    #[test]
    fn guard_drop_preserves_replacement_for_same_task_id() {
        let task_id = TaskId::new("replacement");
        let running_tasks = Arc::new(std::sync::Mutex::new(HashMap::new()));
        let old = Arc::new(RunningTask {
            cancellation: CancellationToken::new(),
        });
        let replacement = Arc::new(RunningTask {
            cancellation: CancellationToken::new(),
        });
        running_tasks
            .lock()
            .expect("running task state is valid")
            .insert(task_id.clone(), Arc::clone(&old));
        let guard = RunningTaskGuard {
            tasks: Arc::clone(&running_tasks),
            task_id: task_id.clone(),
            running_task: Arc::clone(&old),
        };
        running_tasks
            .lock()
            .expect("running task state is valid")
            .insert(task_id.clone(), Arc::clone(&replacement));

        drop(guard);

        let running_tasks = running_tasks.lock().expect("running task state is valid");
        assert_eq!(running_tasks.len(), 1);
        assert!(
            running_tasks
                .get(&task_id)
                .is_some_and(|current| Arc::ptr_eq(current, &replacement))
        );
    }
}
