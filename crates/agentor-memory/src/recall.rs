/// Extracts up to twelve distinct, significant lowercase terms for memory recall.
pub fn recall_terms(query: &str) -> Vec<String> {
    let mut terms = Vec::new();
    for term in query
        .split(|ch: char| !ch.is_alphanumeric())
        .filter(|term| !term.is_empty())
        .take(128)
    {
        if term.len() > 64 || term.chars().count() < 4 {
            continue;
        }
        let term = lowercase(term);
        if matches!(
            term.as_str(),
            "about"
                | "also"
                | "could"
                | "does"
                | "from"
                | "have"
                | "please"
                | "should"
                | "that"
                | "this"
                | "what"
                | "when"
                | "where"
                | "which"
                | "will"
                | "with"
                | "would"
                | "если"
                | "какие"
                | "какой"
                | "когда"
                | "можно"
                | "нужно"
                | "пожалуйста"
                | "чтобы"
                | "этого"
        ) || terms.contains(&term)
        {
            continue;
        }
        terms.push(term);
        if terms.len() == 12 {
            break;
        }
    }
    terms
}

pub(super) fn lowercase(text: &str) -> String {
    text.chars().flat_map(char::to_lowercase).collect()
}
