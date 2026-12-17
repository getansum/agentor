//! Реестр локальных асинхронных операций runtime. Запуск требует активного Tokio runtime.
//!
//! Итоги хранятся в памяти до освобождения реестра и соответствующих дескрипторов.
//! Foreground и background отличаются выбором вызывающего: ждать итог или вернуть ID.
//! Runtime сам запрашивает отмену при завершении владельца и ждёт нужные операции.
//! Реестр не запускает процессы, не разрешает конфликты записи и не назначает приоритеты.

mod registry;
mod task;

pub use registry::{TaskExecution, TaskRegistry, wait_all, wait_any};
pub use task::{
    TaskHandle, TaskId, TaskInfo, TaskKind, TaskOutcome, TaskOwner, TaskSnapshot, TaskStatus,
    TaskSubscription,
};
pub use tokio_util::sync::CancellationToken;
