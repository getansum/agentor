//! Локальные индексы Rust-символов в памяти и клиент LSP. Вызывающий код
//! определяет границы workspace и загружает исходники.

mod cache;
mod index;
mod lsp;
mod rust;
mod symbol;

pub use async_lsp::lsp_types::{DocumentChanges, OneOf, TextEdit, WorkspaceEdit};
pub use cache::RustSymbolCache;
pub use index::{FileSymbols, FileUpdate, IndexError, SymbolIndex};
pub use lsp::{LanguageServer, LanguageServerError, Position, Query};
pub use symbol::{SourcePosition, SourceRange, Symbol, SymbolKind};
