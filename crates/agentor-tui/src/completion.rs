//! Local completion for a fragment of the draft. Providers own syntax, never key handling.
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use nucleo_matcher::{
    Matcher, Utf32Str,
    pattern::{AtomKind, CaseMatching, Normalization, Pattern},
};
use std::{cmp::Reverse, sync::Arc};
use tui_input::Input;

#[derive(Clone)]
pub struct Candidate {
    pub value: String,
    pub detail: String,
    pub search_detail: bool,
    pub append_space: bool,
}

impl Candidate {
    pub fn new(value: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            value: value.into(),
            detail: detail.into(),
            search_detail: false,
            append_space: false,
        }
    }
}

/// Replace bytes from `start` through the cursor. Empty queries keep provider order.
#[derive(Default)]
pub struct Completions {
    pub start: usize,
    pub hint: String,
    pub items: Vec<Candidate>,
    pub submit_as_typed: bool,
    pub prepend_space: bool,
    /// Provider already filtered and ranked this list.
    pub ranked: bool,
}

/// Receives the draft up to the cursor and whether a foreground turn is running.
pub type Suggest = Box<dyn Fn(&str, bool) -> Option<Completions> + Send>;

#[derive(Default, Clone)]
pub(crate) struct Menu {
    pub data: Arc<Completions>,
    pub selected: Option<usize>,
    pub ghost: String,
}

impl PartialEq for Menu {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.data, &other.data) && self.selected == other.selected
    }
}

#[derive(Default)]
pub(crate) struct Completion {
    pub answer: bool,
    pub provider: Option<Suggest>,
    matcher: Option<Matcher>,
    last: Option<(String, bool)>,
    pub menu: Option<Menu>,
}

impl Completion {
    pub fn answers(options: Vec<String>) -> Self {
        let mut state = Self::new(Box::new(move |line, _| {
            line.is_empty().then(|| Completions {
                items: options
                    .iter()
                    .enumerate()
                    .map(|(i, label)| Candidate::new((i + 1).to_string(), label))
                    .collect(),
                submit_as_typed: true,
                ..Default::default()
            })
        }));
        state.answer = true;
        state
    }
    pub fn new(provider: Suggest) -> Self {
        Self {
            provider: Some(provider),
            ..Default::default()
        }
    }
    pub fn update(&mut self, editor: &Input, running: bool) {
        let Some(provider) = &self.provider else {
            return;
        };
        let line = editor.value();
        if line.contains('\n')
            || editor.cursor() != line.chars().count()
            || line.is_empty() && !self.answer
        {
            self.last = None;
            self.menu = None;
            return;
        }
        if self
            .last
            .as_ref()
            .is_some_and(|(old, busy)| old == line && *busy == running)
        {
            return;
        }
        self.last = Some((line.to_owned(), running));
        self.menu = None;
        let Some(mut data) = provider(line, running) else {
            return;
        };
        let Some(query) = line.get(data.start..) else {
            return;
        };
        if !data.ranked && !query.is_empty() && !data.items.is_empty() {
            let matcher = self
                .matcher
                .get_or_insert_with(|| Matcher::new(nucleo_matcher::Config::DEFAULT));
            rank(&mut data.items, query, matcher);
        }
        let mut ghost = String::new();
        if let Some(first) = data.items.first()
            && !query.is_empty()
            && let Some(rest) = first.value.strip_prefix(query)
            && !data.items[1..]
                .iter()
                .any(|item| item.value.starts_with(query))
        {
            ghost = rest.to_owned();
        }
        if data.items.is_empty() && data.hint.is_empty() {
            return;
        }
        let selected = (!data.submit_as_typed && !data.items.is_empty()).then_some(0);
        self.menu = Some(Menu {
            data: Arc::new(data),
            selected,
            ghost,
        });
    }

    pub fn handle(&mut self, key: KeyEvent, editor: &mut Input) -> bool {
        let Some(menu) = &mut self.menu else {
            return false;
        };
        use KeyCode::*;
        let shift = key.modifiers == KeyModifiers::SHIFT;
        if !key.modifiers.is_empty() && !(shift && matches!(key.code, Tab | BackTab)) {
            return false;
        }
        if key.code == Esc {
            self.menu = None;
            return !self.answer;
        }
        let n = menu.data.items.len();
        if n == 0 {
            return matches!(key.code, Tab | BackTab);
        }
        let index = menu.selected.unwrap_or(0);
        match key.code {
            Up | BackTab | Tab if key.code != Tab || shift => {
                menu.selected = Some(menu.selected.map_or(n - 1, |i| (i + n - 1) % n))
            }
            Down => menu.selected = Some(menu.selected.map_or(0, |i| (i + 1) % n)),
            PageUp => menu.selected = Some(index.saturating_sub(8)),
            PageDown => menu.selected = Some((index + 8).min(n - 1)),
            Enter if menu.selected.is_none() => return false,
            Right if menu.ghost.is_empty() || index != 0 => return false,
            Tab | Enter | Right => {
                let item = &menu.data.items[index];
                let mut next = editor.value()[..menu.data.start].to_owned();
                if menu.data.prepend_space {
                    next.push(' ');
                }
                next.push_str(&item.value);
                if item.append_space {
                    next.push(' ');
                }
                *editor = Input::from(next);
                self.last = None;
                self.menu = None;
            }
            _ => return false,
        }
        true
    }
}

fn rank(items: &mut Vec<Candidate>, query: &str, matcher: &mut Matcher) {
    let pattern = Pattern::new(
        query,
        CaseMatching::Ignore,
        Normalization::Never,
        AtomKind::Fuzzy,
    );
    let needle = query.to_lowercase();
    let mut buf = Vec::new();
    let mut matches: Vec<_> = items
        .drain(..)
        .filter_map(|item| {
            let name = item.value.to_lowercase();
            let priority = if name == needle {
                0
            } else if name.starts_with(&needle) {
                1
            } else if name.contains(&needle) {
                2
            } else {
                3
            };
            let score = pattern
                .score(Utf32Str::new(&item.value, &mut buf), matcher)
                .or_else(|| {
                    if !item.search_detail {
                        return None;
                    }
                    pattern.score(Utf32Str::new(&item.detail, &mut buf), matcher)
                })?;
            // Prefer a dense abbreviation (mdl → model) over scattered word boundaries
            // (memory-delete). Keep the provider's order for ordinary prefixes.
            let score = if priority <= 1 {
                0
            } else {
                u64::from(score) * 100 / (8 + name.chars().count() as u64)
            };
            Some(((priority, Reverse(score)), item))
        })
        .collect();
    matches.sort_by_key(|(key, _)| *key);
    items.extend(matches.into_iter().map(|(_, item)| item));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rank_prefers_prefix_then_substring_then_fuzzy_and_supports_unicode_titles() {
        let mut matcher = Matcher::new(nucleo_matcher::Config::DEFAULT);
        let mut commands = ["/memory-delete", "/model"]
            .map(|s| Candidate::new(s, ""))
            .to_vec();
        rank(&mut commands, "/mdl", &mut matcher);
        assert_eq!(commands[0].value, "/model");
        let mut items = ["a-b-c", "xxabc", "abcde", "abc", "xyz"]
            .map(|s| Candidate::new(s, ""))
            .to_vec();
        rank(&mut items, "ABC", &mut matcher);
        assert_eq!(
            items.iter().map(|c| c.value.as_str()).collect::<Vec<_>>(),
            ["abc", "abcde", "xxabc", "a-b-c"]
        );
        let mut item = Candidate::new("42", "Авторизация");
        item.search_detail = true;
        items.push(item);
        rank(&mut items, "автрз", &mut matcher);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].value, "42");
    }

    #[test]
    fn completion_does_not_execute_or_restore_dismissed_choices_on_idle_ticks() {
        let mut state = Completion::new(Box::new(|line, _| {
            Some(Completions {
                start: line.find(' ').map_or(line.len(), |i| i + 1),
                items: vec![
                    Candidate::new("provider/sapphire", ""),
                    Candidate::new("provider/opal", ""),
                ],
                submit_as_typed: line == "/model",
                prepend_space: line == "/model",
                ..Default::default()
            })
        }));
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        let mut input = Input::from("/model");
        state.update(&input, true);
        assert!(!state.handle(key(KeyCode::Enter), &mut input));
        assert!(state.handle(key(KeyCode::Up), &mut input));
        assert!(state.handle(key(KeyCode::Enter), &mut input));
        assert_eq!(input.value(), "/model provider/opal");
        input = Input::from("/model sphr");
        state.update(&input, true);
        assert!(state.handle(key(KeyCode::Esc), &mut input));
        state.update(&input, true);
        assert!(state.menu.is_none());
        assert_eq!(input.value(), "/model sphr");
        state.update(&input, false);
        assert!(state.handle(key(KeyCode::Tab), &mut input));
        assert_eq!(input.value(), "/model provider/sapphire");
    }
}
