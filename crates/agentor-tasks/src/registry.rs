use std::collections::HashMap;
use std::future::Future;
use std::num::NonZeroU16;
use std::sync::{Arc, Mutex, PoisonError};

use agentor_diagnostics::Instrument;
use futures_util::future::join_all;
use futures_util::stream::{FuturesUnordered, StreamExt};
use tokio::runtime::Handle;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

use crate::task::{TaskHandle, TaskId, TaskInfo, TaskKind, TaskOutcome, TaskOwner};

/// Реестр с общими для всех операций типами результата и ошибки.
/// Дескрипторы и результаты сохраняются до освобождения реестра; вытеснения нет.
/// Освобождение реестра не останавливает операции, уже переданные Tokio.
pub struct TaskRegistry<T, E> {
    tasks: Mutex<Vec<TaskHandle<T, E>>>,
    limits: HashMap<TaskKind, Arc<Semaphore>>,
}

impl<T, E> Default for TaskRegistry<T, E> {
    fn default() -> Self {
        Self::new([])
    }
}

impl<T, E> TaskRegistry<T, E> {
    /// Отсутствующий класс не ограничен. При повторе класса берётся последний лимит.
    pub fn new(limits: impl IntoIterator<Item = (TaskKind, NonZeroU16)>) -> Self {
        Self::with_shared_limits(
            limits
                .into_iter()
                .map(|(kind, count)| (kind, Arc::new(Semaphore::new(usize::from(count.get()))))),
        )
    }

    /// Share scheduling limits without sharing task IDs, ownership or outcomes.
    pub fn with_shared_limits(
        limits: impl IntoIterator<Item = (TaskKind, Arc<Semaphore>)>,
    ) -> Self {
        Self {
            tasks: Mutex::new(Vec::new()),
            limits: limits.into_iter().collect(),
        }
    }

    /// Register work whose scheduling is controlled by another queue.
    /// The returned producer publishes start and outcome; dropping it interrupts the task.
    /// The producer acknowledges cancellation after removing work from the queue.
    pub fn register(&self, info: TaskInfo) -> TaskExecution<T, E> {
        self.insert(info, true)
    }

    fn insert(&self, info: TaskInfo, acknowledge_queued_cancel: bool) -> TaskExecution<T, E> {
        let mut tasks = self.tasks.lock().unwrap_or_else(PoisonError::into_inner);
        let task = TaskHandle::new(TaskId(tasks.len()), info, acknowledge_queued_cancel);
        tasks.push(task.clone());
        TaskExecution(task)
    }

    pub fn get(&self, id: TaskId) -> Option<TaskHandle<T, E>> {
        self.tasks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(id.0)
            .cloned()
    }

    /// Снимок списка в порядке регистрации. Состояние каждого дескриптора обновляется независимо.
    pub fn list(&self) -> Vec<TaskHandle<T, E>> {
        self.tasks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Запрашивает отмену у зарегистрированных на момент вызова задач владельца.
    /// Возвращает число новых запросов; не запрещает регистрацию последующих задач.
    pub fn cancel_owner(&self, owner: &TaskOwner) -> usize {
        self.list()
            .into_iter()
            .filter(|task| &task.info().owner == owner && task.cancel())
            .count()
    }
}

impl<T: Send + Sync + 'static, E: Send + Sync + 'static> TaskRegistry<T, E> {
    /// Регистрирует операцию и передаёт её текущему Tokio runtime.
    /// Фабрика вызывается только при старте. Операция получает дочерний токен отмены.
    /// Слот удерживается до выхода операции, включая очистку при отмене. Поэтому
    /// операция не должна ждать зависимую задачу, которой может не хватить слота того же класса.
    /// При уничтожении future без итога (например, при остановке runtime) итог — `Interrupted`.
    ///
    /// # Panics
    ///
    /// Без текущего Tokio runtime.
    pub fn spawn<F, Fut>(&self, info: TaskInfo, operation: F) -> TaskHandle<T, E>
    where
        F: FnOnce(CancellationToken) -> Fut + Send + 'static,
        Fut: Future<Output = TaskOutcome<T, E>> + Send + 'static,
    {
        let runtime = Handle::current();
        let limit = self.limits.get(&info.kind).cloned();
        let task = self.insert(info, false);
        let handle = task.handle().clone();

        let queued = std::time::Instant::now();
        static NEXT_TASK_TRACE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let task_trace_id = NEXT_TASK_TRACE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let span = agentor_diagnostics::info_span!("task", task_trace_id, task_id = handle.id().0, kind = ?handle.info().kind, workspace = %handle.info().workspace.display());
        let running = task;
        span.in_scope(|| agentor_diagnostics::info!(event = "task_queued"));
        drop(runtime.spawn(async move {
            let task = running;
            let cancellation = task.handle().cancellation().clone();
            let _permit = match limit {
                Some(limit) => tokio::select! {
                    () = cancellation.cancelled() => {
                        agentor_diagnostics::info!(event = "task_cancelled_before_start", queued_ms = queued.elapsed().as_millis() as u64);
                        return;
                    }
                    permit = limit.acquire_owned() => match permit {
                        Ok(permit) => Some(permit),
                        Err(_) => return,
                    },
                },
                None => None,
            };
            if task.start() {
                let started = std::time::Instant::now();
                agentor_diagnostics::info!(event = "task_started", queued_ms = queued.elapsed().as_millis() as u64);
                let outcome = operation(cancellation.child_token()).await;
                agentor_diagnostics::info!(event = "task_finished", status = ?outcome.status(), elapsed_ms = started.elapsed().as_millis() as u64);
                task.finish(outcome);
            } else {
                agentor_diagnostics::info!(event = "task_cancelled_before_start", queued_ms = queued.elapsed().as_millis() as u64);
            }
        }.instrument(span)));
        handle
    }
}

/// Exclusive producer of lifecycle events for a registered task.
pub struct TaskExecution<T, E>(TaskHandle<T, E>);

impl<T, E> TaskExecution<T, E> {
    pub fn handle(&self) -> &TaskHandle<T, E> {
        &self.0
    }

    /// Returns false if the task was cancelled before it started.
    pub fn start(&self) -> bool {
        self.0.start()
    }

    pub fn finish(self, outcome: TaskOutcome<T, E>) {
        self.0.finish(outcome);
    }
}

impl<T, E> Drop for TaskExecution<T, E> {
    fn drop(&mut self) {
        if self.0.finish(TaskOutcome::Interrupted) {
            agentor_diagnostics::warn!(event = "task_interrupted");
        }
    }
}

/// Возвращает первый наблюдаемый итог и ID задачи; для пустого списка сразу `None`.
/// Передавайте задачи одного реестра, если нужно однозначно сопоставить ID с задачей.
pub async fn wait_any<T, E>(
    tasks: &[TaskHandle<T, E>],
) -> Option<(TaskId, Arc<TaskOutcome<T, E>>)> {
    let mut waiters: FuturesUnordered<_> = tasks
        .iter()
        .map(|task| async { (task.id(), task.wait().await) })
        .collect();
    waiters.next().await
}

/// Возвращает сохранённые итоги в порядке входного списка, включая повторяющиеся задачи.
pub async fn wait_all<T, E>(tasks: &[TaskHandle<T, E>]) -> Vec<Arc<TaskOutcome<T, E>>> {
    join_all(tasks.iter().map(TaskHandle::wait)).await
}
