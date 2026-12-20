//! Локальное исполнение по прямому вызову доверенного кода приложения.
//! Вызывающий код выбирает программу и принимает решение о разрешении запуска.
//! Процесс наследует окружение и привилегии приложения. Рабочий каталог его не изолирует.

mod exec;
#[cfg(not(all(target_os = "linux", target_env = "musl")))]
mod terminal;
#[cfg(all(target_os = "linux", target_env = "musl"))]
#[path = "terminal_unsupported.rs"]
mod terminal;

pub use exec::{
    CapturedOutput, ExecOutcome, ExecRequest, ExecTermination, LocalExecError, OutputMirror,
    bounded_output, exec, exec_with_output, windowed_output,
};
pub use terminal::{Terminal, TerminalError, TerminalOutput};
pub use tokio_util::sync::CancellationToken;
