use std::fmt;

use crate::merge::{MergeSnapshots, merge_text};

/// Полные UTF-8 снимки до и после одной модификации существующего файла.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TextModification<'a> {
    /// Содержимое до модификации.
    pub before: &'a str,
    /// Содержимое после модификации.
    pub after: &'a str,
}

/// Одно из обратных изменений конфликтует с рассчитанным к этому моменту текстом.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct UndoConflict {
    /// Индекс конфликтующей модификации в исходном срезе, начиная с нуля.
    pub index: usize,
}

impl fmt::Display for UndoConflict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "text undo conflicts at modification index {}",
            self.index
        )
    }
}

impl std::error::Error for UndoConflict {}

/// Рассчитывает выборочную отмену модификаций одного существующего файла в памяти.
///
/// Передайте только выбранные модификации в порядке их применения, от старых к
/// новым; между ними могут быть пропуски. Функция применяет обратные изменения
/// от новых к старым через [`merge_text`], используя `after` как основу и
/// `before` как предлагаемую версию. Независимые правки и окончания строк
/// сохраняются по правилам этого построчного объединения.
/// Пустой список возвращает копию `current`.
///
/// # Errors
///
/// Возвращает [`UndoConflict`] для первого конфликта при обратном обходе.
/// Ошибка не содержит частичного текста.
pub fn undo_text(
    current: &str,
    modifications: &[TextModification<'_>],
) -> Result<String, UndoConflict> {
    let mut current = current.to_owned();
    for (index, modification) in modifications.iter().enumerate().rev() {
        current = merge_text(MergeSnapshots {
            base: modification.after,
            current: &current,
            proposed: modification.before,
        })
        .map_err(|_| UndoConflict { index })?
        .into_owned();
    }
    Ok(current)
}
