//! Small, bounded cache for redrawing the same visible code lines during streaming.
use gpui::{HighlightStyle, StyledText};
use gpui_component::{
    Rope,
    highlighter::{HighlightTheme, SyntaxHighlighter},
};
use std::{cell::RefCell, collections::HashMap, ops::Range, path::Path};

type Highlights = Vec<(Range<usize>, HighlightStyle)>;
#[derive(Default)]
struct Cache {
    parsers: HashMap<&'static str, SyntaxHighlighter>,
    lines: HashMap<(&'static str, String), Highlights>,
}
thread_local! {static CACHE:RefCell<Cache>=RefCell::default();}

pub(super) fn line(text: String, path: &str) -> StyledText {
    if text.trim().is_empty() || text.len() > 2048 {
        return StyledText::new(text);
    }
    let lang = match Path::new(path)
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or_default()
    {
        "rs" => "rust",
        "py" => "python",
        "js" | "jsx" | "mjs" => "javascript",
        "ts" => "typescript",
        "tsx" => "tsx",
        "go" => "go",
        "sh" | "bash" => "bash",
        "yml" | "yaml" => "yaml",
        "json" => "json",
        "toml" => "toml",
        "css" => "css",
        "html" => "html",
        "c" | "h" => "c",
        "cpp" | "hpp" => "cpp",
        "java" => "java",
        _ => return StyledText::new(text),
    };
    CACHE.with_borrow_mut(|cache| {
        let key = (lang, text.clone());
        if let Some(spans) = cache.lines.get(&key) {
            return StyledText::new(text).with_highlights(spans.clone());
        }
        let parser = cache
            .parsers
            .entry(lang)
            .or_insert_with(|| SyntaxHighlighter::new(lang));
        parser.update(None, &Rope::from_str(&text));
        let spans = parser.styles(&(0..text.len()), &HighlightTheme::default_dark());
        if cache.lines.len() >= 512 {
            cache.lines.clear();
        }
        cache.lines.insert(key, spans.clone());
        StyledText::new(text).with_highlights(spans)
    })
}
