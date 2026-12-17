use std::path::PathBuf;

/// Синтаксическая категория объявления Rust.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SymbolKind {
    Function,
    Method,
    AssociatedFunction,
    Struct,
    Enum,
    EnumVariant,
    Union,
    Trait,
    TypeAlias,
    Module,
    Constant,
    Static,
    Macro,
}

/// Координата в переданном UTF-8 исходнике. Все значения начинаются с нуля.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SourcePosition {
    pub byte_offset: usize,
    pub line: usize,
    /// Смещение в байтах от начала строки.
    pub byte_column: usize,
}

/// Полуоткрытый диапазон `[start, end)` в исходнике.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SourceRange {
    pub start: SourcePosition,
    pub end: SourcePosition,
}

/// Именованное объявление, распознанное синтаксически.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Symbol {
    pub path: PathBuf,
    /// Имя как в исходнике, включая префикс `r#` у raw-идентификаторов.
    pub name: String,
    pub kind: SymbolKind,
    pub name_range: SourceRange,
    pub declaration_range: SourceRange,
}
