use super::{
    Color, Menu, ResetColor, SetBackgroundColor, SetForegroundColor, UnicodeWidthStr, accent,
    colors_enabled, fit,
};

impl Menu {
    pub(super) fn rows(&self, width: usize, limit: usize) -> Vec<String> {
        let mut rows = Vec::new();
        if limit == 0 {
            return rows;
        }
        let items = &self.data.items;
        if !self.data.hint.is_empty() && (limit > 1 || items.is_empty()) {
            rows.push(accent(
                &fit(&format!("  {}", self.data.hint), width),
                Color::DarkGrey,
            ));
        }
        if items.is_empty() {
            return rows;
        }
        let room = limit - rows.len();
        let page = room.min(8).min(items.len());
        let page = if items.len() > page && room == page && page > 1 {
            page - 1
        } else {
            page
        };
        let start = (self.selected.unwrap_or(0) + 1).saturating_sub(page);
        let visible = &items[start..start + page];
        let col = visible
            .iter()
            .map(|item| item.value.width())
            .max()
            .unwrap_or(0)
            .min(width.saturating_sub(4));
        for (i, item) in visible.iter().enumerate() {
            let active = self.selected == Some(start + i);
            let prefix = if active { "  ❯ " } else { "    " };
            let name = fit(&format!("{prefix}{}", item.value), width);
            let detail = if width > col + 7 {
                fit(
                    &format!(
                        "{}{}",
                        " ".repeat((col + 6).saturating_sub(name.width())),
                        item.detail
                    ),
                    width.saturating_sub(name.width()),
                )
            } else {
                String::new()
            };
            rows.push(if active && colors_enabled() {
                format!(
                    "{}{}{name}{detail}{ResetColor}",
                    SetBackgroundColor(Color::DarkGrey),
                    SetForegroundColor(Color::White)
                )
            } else {
                format!(
                    "{}{}",
                    accent(&name, Color::Cyan),
                    accent(&detail, Color::DarkGrey)
                )
            });
        }
        if items.len() > page && rows.len() < limit {
            rows.push(accent(
                &fit(
                    &format!("    {}–{} / {}  ↑↓", start + 1, start + page, items.len()),
                    width,
                ),
                Color::DarkGrey,
            ));
        }
        rows
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Candidate, Completions};
    #[test]
    fn hint_only_and_scrolled_pages_respect_available_height() {
        let mut menu = Menu {
            data: Completions {
                hint: "Confirm trust".into(),
                ..Default::default()
            }
            .into(),
            ..Default::default()
        };
        assert!(menu.rows(30, 1)[0].contains("Confirm trust"));
        menu.data = Completions {
            items: (0..40)
                .map(|i| Candidate::new(format!("cmd{i}"), "detail"))
                .collect(),
            hint: "choose".into(),
            ..Default::default()
        }
        .into();
        menu.selected = Some(39);
        for height in 1..15 {
            let rows = menu.rows(30, height);
            assert!(rows.len() <= height);
            assert!(rows.iter().any(|row| row.contains("❯ cmd39")));
        }
    }
}
