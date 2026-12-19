//! Window-local action catalogue. Session labels are not identifiers.
use crate::contracts::Entry;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Command {
    Project,
    Sidebar,
    Notifications,
    Settings,
    Session(i64),
    Activity,
}

pub fn search(entries: &[Entry], query: &str) -> Vec<(String, Command)> {
    use Command::*;
    let query = query.to_lowercase();
    [
        ("Open project…", Project),
        ("Open settings…", Settings),
        ("Toggle sessions sidebar", Sidebar),
        ("Toggle background notifications", Notifications),
        ("Show activity · context, agents, tasks", Activity),
    ]
    .into_iter()
    .map(|(name, cmd)| (name.to_owned(), cmd))
    .chain(entries.iter().map(|e| {
        (
            format!("Session #{} · {}", e.number, e.title),
            Session(e.number),
        )
    }))
    .filter(|(name, _)| {
        let label = name.to_lowercase();
        query.split_whitespace().all(|token| label.contains(token))
    })
    .collect()
}

#[test]
fn matches_words_and_uses_ids() {
    let entries = [1, 2].map(|number| Entry {
        number,
        title: "Проверка".into(),
        busy: false,
        waiting: false,
    });
    assert_eq!(search(&entries, "пров #2")[0].1, Command::Session(2));
    assert_eq!(search(&entries, "AGENTS show")[0].1, Command::Activity);
    assert!(search(&entries, "unknown").is_empty());
}
