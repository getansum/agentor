use std::path::PathBuf;
use std::sync::Arc;
use std::time::SystemTime;

use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

/// Числовой ID, уникальный только в породившем его реестре.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TaskId(pub usize);

/// Класс ресурса, для которого можно задать отдельный лимит.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TaskKind {
    Generation,
    Process,
    Agent,
    Tool,
}

/// Владелец времени жизни; идентификаторы turn и сессии задаёт runtime.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum TaskOwner {
    Turn(String),
    Session(String),
    Runtime,
}

/// Неизменяемые сведения об операции. Родитель указывается для учёта и сам по себе не задаёт отмену.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskInfo {
    pub initiator: String,
    pub owner: TaskOwner,
    pub parent: Option<TaskId>,
    pub workspace: PathBuf,
    pub kind: TaskKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskStatus {
    Queued,
    Running,
    Cancelling,
    Completed,
    Failed,
    Cancelled,
    Interrupted,
}

/// Окончательный итог. `Interrupted` означает, что подтверждённого исхода нет.
#[derive(Debug, PartialEq, Eq)]
pub enum TaskOutcome<T, E> {
    Completed(T),
    Failed(E),
    Cancelled,
    Interrupted,
}

impl<T, E> TaskOutcome<T, E> {
    pub fn status(&self) -> TaskStatus {
        match self {
            Self::Completed(_) => TaskStatus::Completed,
            Self::Failed(_) => TaskStatus::Failed,
            Self::Cancelled => TaskStatus::Cancelled,
            Self::Interrupted => TaskStatus::Interrupted,
        }
    }
}

/// Согласованный снимок состояния. Время берётся из системных часов.
#[derive(Debug)]
pub struct TaskSnapshot<T, E> {
    pub status: TaskStatus,
    pub queued_at: SystemTime,
    pub started_at: Option<SystemTime>,
    pub finished_at: Option<SystemTime>,
    pub outcome: Option<Arc<TaskOutcome<T, E>>>,
}

impl<T, E> Clone for TaskSnapshot<T, E> {
    fn clone(&self) -> Self {
        Self {
            status: self.status,
            queued_at: self.queued_at,
            started_at: self.started_at,
            finished_at: self.finished_at,
            outcome: self.outcome.clone(),
        }
    }
}

/// Независимая подписка на текущее состояние одной задачи.
/// Освобождение подписки не отменяет задачу.
pub struct TaskSubscription<T, E> {
    receiver: Option<watch::Receiver<TaskSnapshot<T, E>>>,
}

impl<T, E> TaskSubscription<T, E> {
    /// Первый вызов сразу возвращает последний доступный снимок. Следующие вызовы
    /// ждут изменения и возвращают самый свежий снимок: несколько изменений могут
    /// объединиться в одно наблюдение, промежуточные статусы могут быть пропущены.
    ///
    /// Итоговый снимок содержит сохранённый итог и выдаётся один раз на подписку,
    /// в том числе при подписке после завершения. После него `next` сразу возвращает
    /// `None`, даже если дескриптор или реестр ещё жив. Если источник закрылся раньше,
    /// `None` возвращается после последнего ещё не прочитанного снимка.
    /// Прерывание ожидания не помечает новый снимок прочитанным.
    pub async fn next(&mut self) -> Option<TaskSnapshot<T, E>> {
        let receiver = self.receiver.as_mut()?;
        if receiver.changed().await.is_err() {
            self.receiver = None;
            return None;
        }
        let snapshot = receiver.borrow_and_update().clone();
        if snapshot.outcome.is_some() {
            self.receiver = None;
        }
        Some(snapshot)
    }
}

/// Дескриптор наблюдения и отмены. Его освобождение не влияет на выполнение.
pub struct TaskHandle<T, E> {
    record: Arc<TaskRecord<T, E>>,
}

struct TaskRecord<T, E> {
    id: TaskId,
    info: TaskInfo,
    state: watch::Sender<TaskSnapshot<T, E>>,
    cancellation: CancellationToken,
    acknowledge_queued_cancel: bool,
}

impl<T, E> Clone for TaskHandle<T, E> {
    fn clone(&self) -> Self {
        Self {
            record: Arc::clone(&self.record),
        }
    }
}

impl<T, E> TaskHandle<T, E> {
    pub(crate) fn new(id: TaskId, info: TaskInfo, acknowledge_queued_cancel: bool) -> Self {
        Self {
            record: Arc::new(TaskRecord {
                id,
                info,
                state: watch::Sender::new(TaskSnapshot {
                    status: TaskStatus::Queued,
                    queued_at: SystemTime::now(),
                    started_at: None,
                    finished_at: None,
                    outcome: None,
                }),
                cancellation: CancellationToken::new(),
                acknowledge_queued_cancel,
            }),
        }
    }

    pub fn id(&self) -> TaskId {
        self.record.id
    }

    pub fn info(&self) -> &TaskInfo {
        &self.record.info
    }

    pub fn snapshot(&self) -> TaskSnapshot<T, E> {
        self.record.state.borrow().clone()
    }

    /// Создаёт подписку с независимой позицией чтения. См. [`TaskSubscription::next`].
    pub fn subscribe(&self) -> TaskSubscription<T, E> {
        let mut receiver = self.record.state.subscribe();
        receiver.mark_changed();
        TaskSubscription {
            receiver: Some(receiver),
        }
    }

    /// Возвращает `true`, если принят новый запрос. Задача в очереди не запустится.
    /// После старта операция сама подтверждает отмену своим итогом; возможны и успех,
    /// и ошибка, если операция завершилась до обработки запроса.
    pub fn cancel(&self) -> bool {
        let accepted = self
            .record
            .state
            .send_if_modified(|state| match state.status {
                TaskStatus::Queued if !self.record.acknowledge_queued_cancel => {
                    state.finish(TaskOutcome::Cancelled);
                    true
                }
                TaskStatus::Queued => {
                    state.status = TaskStatus::Cancelling;
                    true
                }
                TaskStatus::Running => {
                    state.status = TaskStatus::Cancelling;
                    true
                }
                _ => false,
            });
        if accepted {
            self.record.cancellation.cancel();
        }
        accepted
    }

    /// Возвращает сохранённый итог, даже если ожидание началось после завершения.
    /// Несколько ожидающих получают один и тот же итог. Прерванное ожидание можно повторить.
    pub async fn wait(&self) -> Arc<TaskOutcome<T, E>> {
        let mut receiver = self.record.state.subscribe();
        loop {
            if let Some(outcome) = receiver.borrow_and_update().outcome.clone() {
                return outcome;
            }
            if receiver.changed().await.is_err() {
                unreachable!("task handle owns the state sender");
            }
        }
    }

    /// Wait for an explicit cancellation request, independently of the result.
    pub async fn cancellation_requested(&self) {
        self.record.cancellation.cancelled().await;
    }

    pub(crate) fn cancellation(&self) -> &CancellationToken {
        &self.record.cancellation
    }

    pub(crate) fn start(&self) -> bool {
        self.record.state.send_if_modified(|state| {
            if state.status != TaskStatus::Queued {
                return false;
            }
            state.status = TaskStatus::Running;
            state.started_at = Some(SystemTime::now());
            true
        })
    }

    pub(crate) fn finish(&self, outcome: TaskOutcome<T, E>) -> bool {
        self.record.state.send_if_modified(|state| {
            if state.outcome.is_some() {
                return false;
            }
            state.finish(outcome);
            true
        })
    }
}

impl<T, E> TaskSnapshot<T, E> {
    fn finish(&mut self, outcome: TaskOutcome<T, E>) {
        self.status = outcome.status();
        self.finished_at = Some(SystemTime::now());
        self.outcome = Some(Arc::new(outcome));
    }
}
