use std::borrow::Cow;
use std::fmt;

/// Полные снимки одного текста для трёхстороннего объединения.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MergeSnapshots<'a> {
    /// Общая основа для обеих версий.
    pub base: &'a str,
    /// Текущая версия текста.
    pub current: &'a str,
    /// Предлагаемая версия, построенная на основе `base`.
    pub proposed: &'a str,
}

/// Построчное объединение обнаружило несовместимые изменения.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MergeConflict;

impl fmt::Display for MergeConflict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("text changes conflict")
    }
}

impl std::error::Error for MergeConflict {}

/// Объединяет изменения относительно общей основы в памяти, на уровне строк.
/// Содержимое выбранных строк, включая их окончания, сохраняется без нормализации.
/// Если сравнения снимков достаточно, результат заимствует один из них.
/// Изменения без общей неизменённой строки между ними могут попасть в один блок
/// и считаться конфликтом.
///
/// # Errors
///
/// Возвращает [`MergeConflict`], если построчное объединение обнаружило конфликт.
/// Ошибка не содержит частичного текста или маркеров конфликта.
pub fn merge_text(snapshots: MergeSnapshots<'_>) -> Result<Cow<'_, str>, MergeConflict> {
    let MergeSnapshots {
        base,
        current,
        proposed,
    } = snapshots;

    if current == proposed || proposed == base {
        return Ok(Cow::Borrowed(current));
    }
    if current == base {
        return Ok(Cow::Borrowed(proposed));
    }

    diffy::merge(base, current, proposed)
        .map(Cow::Owned)
        .map_err(|_| MergeConflict)
}
