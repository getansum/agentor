//! Map transcript roles to GPUI labels and glyphs without coupling the projection to GPUI.
pub(super) use agentor_desktop_model::conversation::{Row, ViewModel};
use gpui_component::IconName;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Role {
    User,
    Agent,
    /// Text of the agent that a stop or a failure cut off.
    Interrupted,
    Question,
}

/// GPUI Component 0.5 lays out tight Markdown list items as horizontal
/// children. Give each item a paragraph, preserving inline markup and source
/// offsets for fenced code, nested lists and ordered markers.
pub(super) fn markdown(source: &str) -> gpui::SharedString {
    use pulldown_cmark::{Event, Parser, Tag, TagEnd};
    let mut output = String::new();
    let mut end = 0;
    let mut lists = Vec::new();
    for (event, range) in Parser::new(source).into_offset_iter() {
        match event {
            Event::Start(Tag::List(start)) => lists.push(start),
            Event::End(TagEnd::List(_)) => {
                lists.pop();
            }
            Event::Start(Tag::Item) => {
                let start = range.start;
                let marker = source[start..]
                    .split_ascii_whitespace()
                    .next()
                    .unwrap_or_default();
                if start < end || marker.is_empty() {
                    continue;
                }
                let prefix = &source[end..start];
                let content = prefix.trim_end_matches([' ', '\t']);
                output.push_str(content);
                if !output.is_empty() && !output.ends_with("\n\n") {
                    output.push('\n');
                }
                for _ in 1..lists.len() {
                    output.push('\u{2003}');
                }
                if let Some(Some(number)) = lists.last_mut() {
                    output.push_str(&format!("{number}\\."));
                    *number += 1;
                } else {
                    output.push('•');
                }
                end = start + marker.len();
            }
            _ => {}
        }
    }
    if end == 0 {
        return gpui::SharedString::from(source.to_owned());
    }
    output.push_str(&source[end..]);
    output.into()
}

pub(super) fn author(role: Role) -> (&'static str, IconName) {
    match role {
        Role::User => ("You", IconName::User),
        Role::Agent => ("Agentor", IconName::Bot),
        Role::Interrupted => ("Agentor · interrupted", IconName::Bot),
        Role::Question => ("Question", IconName::Bot),
    }
}
