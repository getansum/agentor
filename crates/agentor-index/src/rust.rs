use std::path::Path;

use tree_sitter::{LanguageError, Node, Parser, Point};

use crate::symbol::{SourcePosition, SourceRange, Symbol, SymbolKind};

pub(crate) struct RustParser(Parser);

pub(crate) struct ParsedFile {
    pub(crate) symbols: Vec<Symbol>,
    pub(crate) has_syntax_errors: bool,
}

impl RustParser {
    pub(crate) fn new() -> Result<Self, LanguageError> {
        let mut parser = Parser::new();
        parser.set_language(&tree_sitter_rust::LANGUAGE.into())?;
        Ok(Self(parser))
    }

    pub(crate) fn parse(&mut self, path: &Path, source: &str) -> Option<ParsedFile> {
        let tree = self.0.parse(source, None)?;
        let root = tree.root_node();
        let mut cursor = root.walk();
        let mut symbols = Vec::new();

        loop {
            if let Some(symbol) = extract_symbol(cursor.node(), path, source) {
                symbols.push(symbol);
            }

            if cursor.goto_first_child() {
                continue;
            }
            while !cursor.goto_next_sibling() {
                if !cursor.goto_parent() {
                    return Some(ParsedFile {
                        symbols,
                        has_syntax_errors: root.has_error(),
                    });
                }
            }
        }
    }
}

fn extract_symbol(node: Node<'_>, path: &Path, source: &str) -> Option<Symbol> {
    let kind = match node.kind() {
        "function_item" | "function_signature_item" => function_kind(node),
        "struct_item" => SymbolKind::Struct,
        "enum_item" => SymbolKind::Enum,
        "enum_variant" => SymbolKind::EnumVariant,
        "union_item" => SymbolKind::Union,
        "trait_item" => SymbolKind::Trait,
        "type_item" | "associated_type" => SymbolKind::TypeAlias,
        "mod_item" => SymbolKind::Module,
        "const_item" => SymbolKind::Constant,
        "static_item" => SymbolKind::Static,
        "macro_definition" => SymbolKind::Macro,
        _ => return None,
    };
    let name_node = node.child_by_field_name("name")?;
    let name = source.get(name_node.byte_range())?;
    if name.is_empty() || name_node.has_error() {
        return None;
    }

    Some(Symbol {
        path: path.to_path_buf(),
        name: name.to_owned(),
        kind,
        name_range: source_range(name_node),
        declaration_range: source_range(node),
    })
}

fn function_kind(node: Node<'_>) -> SymbolKind {
    let associated = node
        .parent()
        .filter(|parent| parent.kind() == "declaration_list")
        .and_then(|parent| parent.parent())
        .is_some_and(|owner| matches!(owner.kind(), "impl_item" | "trait_item"));
    if !associated {
        return SymbolKind::Function;
    }

    if let Some(parameters) = node.child_by_field_name("parameters") {
        let mut cursor = parameters.walk();
        if parameters.named_children(&mut cursor).any(|parameter| {
            parameter.kind() == "self_parameter"
                || parameter
                    .child_by_field_name("pattern")
                    .is_some_and(|pattern| pattern.kind() == "self")
        }) {
            return SymbolKind::Method;
        }
    }
    SymbolKind::AssociatedFunction
}

fn source_range(node: Node<'_>) -> SourceRange {
    SourceRange {
        start: source_position(node.start_byte(), node.start_position()),
        end: source_position(node.end_byte(), node.end_position()),
    }
}

fn source_position(byte_offset: usize, point: Point) -> SourcePosition {
    SourcePosition {
        byte_offset,
        line: point.row,
        byte_column: point.column,
    }
}
