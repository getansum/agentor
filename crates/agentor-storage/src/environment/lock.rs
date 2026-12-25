//! Межпроцессное владение диалогом.
//!
//! Владелец записи берёт исключительную блокировку ОС на файле в `locks/`.
//! Занятый диалог даёт [`EnvironmentError::ConversationBusy`]; второй клиент
//! продолжает читать подтверждённую историю. Освобождение не удаляет файл
//! блокировки.

use std::fs;

use super::EnvironmentStore;
use super::error::EnvironmentError;
use super::ids::ConversationId;

/// Захваченное исключительное владение диалогом. Отпускается при сбросе.
pub struct ConversationLock {
    conversation: ConversationId,
    /// `None` for an environment in memory: no other process can open it.
    file: Option<fs::File>,
}

impl ConversationLock {
    /// Диалог, владельцем которого является этот процесс.
    pub fn conversation(&self) -> &ConversationId {
        &self.conversation
    }
}

impl Drop for ConversationLock {
    fn drop(&mut self) {
        // The lock file itself stays on disk; only the OS lock is released.
        if let Some(file) = &self.file {
            let _ = file.unlock();
        }
    }
}

impl EnvironmentStore {
    /// Захватывает исключительную блокировку ОС по `ConversationId`.
    ///
    /// Возвращает [`EnvironmentError::ConversationBusy`], если диалог уже
    /// принадлежит другому клиенту или процессу. После захвата вызывающий
    /// код перечитывает ревизию и незавершённые действия; запоздалый ответ
    /// закрытого экземпляра отклоняется отдельно.
    pub fn acquire_conversation(
        &self,
        conversation: &ConversationId,
    ) -> Result<ConversationLock, EnvironmentError> {
        let Some(root) = self.root() else {
            return Ok(ConversationLock {
                conversation: conversation.clone(),
                file: None,
            });
        };
        let path = root
            .locks_path()
            .join(format!("{}.lock", conversation.as_str()));
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        match file.try_lock() {
            Ok(()) => {
                agentor_diagnostics::debug!(event = "conversation_locked", conversation = %conversation);
                Ok(ConversationLock {
                    conversation: conversation.clone(),
                    file: Some(file),
                })
            }
            Err(std::fs::TryLockError::WouldBlock) => {
                agentor_diagnostics::debug!(event = "conversation_lock_busy", conversation = %conversation);
                Err(EnvironmentError::ConversationBusy {
                    id: conversation.clone(),
                })
            }
            Err(std::fs::TryLockError::Error(error)) => Err(error.into()),
        }
    }
}
