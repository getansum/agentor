use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use thiserror::Error;

use crate::{rust::RustParser, symbol::Symbol};

#[derive(Debug, Error)]
pub enum IndexError {
    #[error("не удалось подключить грамматику Rust: {0}")]
    RustGrammar(#[from] tree_sitter::LanguageError),
    #[error("Tree-sitter не вернул синтаксическое дерево Rust")]
    ParseIncomplete,
}

/// Итог замены снимка символов одного файла.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileUpdate {
    pub symbol_count: usize,
    /// Синтаксические ошибки в дереве не мешают сохранять распознанные объявления.
    pub has_syntax_errors: bool,
}

/// Declarations and syntax status from one complete Rust source snapshot.
pub struct FileSymbols {
    symbols: Vec<Symbol>,
    has_syntax_errors: bool,
}

impl FileSymbols {
    pub(crate) fn parse_rust(path: &Path, source: &str) -> Result<Self, IndexError> {
        Self::parse(&mut RustParser::new()?, path, source)
    }

    fn parse(parser: &mut RustParser, path: &Path, source: &str) -> Result<Self, IndexError> {
        let parsed = parser
            .parse(path, source)
            .ok_or(IndexError::ParseIncomplete)?;
        Ok(Self {
            symbols: parsed.symbols,
            has_syntax_errors: parsed.has_syntax_errors,
        })
    }

    /// Returns declarations in source order.
    pub fn symbols(&self) -> &[Symbol] {
        &self.symbols
    }

    pub fn update(&self) -> FileUpdate {
        FileUpdate {
            symbol_count: self.symbols.len(),
            has_syntax_errors: self.has_syntax_errors,
        }
    }

    pub(crate) fn retained_bytes(&self) -> usize {
        self.symbols.capacity() * size_of::<Symbol>()
            + self
                .symbols
                .iter()
                .map(|symbol| symbol.name.capacity() + symbol.path.capacity())
                .sum::<usize>()
    }
}

/// Индекс последнего принятого содержимого каждого пути.
///
/// Пути служат ключами `Path` без обращения к диску. Передавайте одинаковое
/// представление пути для всех операций с одним файлом. Индекс не читает файлы
/// и не хранит их исходный текст.
pub struct SymbolIndex {
    parser: RustParser,
    files: BTreeMap<PathBuf, FileSymbols>,
}

impl SymbolIndex {
    pub fn new() -> Result<Self, IndexError> {
        Ok(Self {
            parser: RustParser::new()?,
            files: BTreeMap::new(),
        })
    }

    /// Синхронно заменяет все символы пути результатом разбора нового исходника.
    /// При `Err` предыдущий снимок сохраняется. Если синтаксис неполный, снимок
    /// заменяется даже тогда, когда в новом дереве ни один символ не распознан.
    pub fn update_rust(
        &mut self,
        path: impl AsRef<Path>,
        source: &str,
    ) -> Result<FileUpdate, IndexError> {
        let path = path.as_ref();
        let parsed = FileSymbols::parse(&mut self.parser, path, source)?;
        let update = parsed.update();
        self.files.insert(path.to_path_buf(), parsed);
        Ok(update)
    }

    /// Удаляет снимок и возвращает `true`, если этот путь был в индексе.
    pub fn remove_file(&mut self, path: impl AsRef<Path>) -> bool {
        self.files.remove(path.as_ref()).is_some()
    }

    /// Возвращает символы в порядке исходника. `None` означает, что пути нет в индексе.
    pub fn symbols_in_file(&self, path: impl AsRef<Path>) -> Option<&[Symbol]> {
        self.files.get(path.as_ref()).map(FileSymbols::symbols)
    }

    /// Ищет подстроку имени с учётом регистра. Пустой запрос возвращает все
    /// символы. Результаты упорядочены по пути, затем по позиции в исходнике.
    pub fn search(&self, name: &str) -> impl Iterator<Item = &Symbol> {
        self.files
            .values()
            .flat_map(FileSymbols::symbols)
            .filter(move |symbol| symbol.name.contains(name))
    }
}
