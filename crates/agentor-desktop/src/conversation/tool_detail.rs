use super::*;
use agentor_desktop_model::activity::ToolDetail;

impl Conversation {
    pub(super) fn tool_detail(&self, tool: &ToolDetail) -> impl IntoElement {
        let output = self.live_tools.get(&tool.id);
        let result = tool.result.as_deref().map(|raw| {
            serde_json::from_str::<serde_json::Value>(raw)
                .ok()
                .and_then(|json| serde_json::to_string_pretty(&json).ok())
                .unwrap_or_else(|| raw.to_owned())
        });
        let arguments = agentor_desktop_model::tool_detail::Props::new(&tool.name, &tool.arguments);
        div()
            .id(("tool-details", tool.key))
            .max_h(px(320.))
            .overflow_y_scroll()
            .mx_2()
            .mb_2()
            .p_2()
            .bg(rgb(RAISED))
            .rounded(px(5.))
            .font_family("Lilex")
            .text_size(px(12.))
            .line_height(px(17.))
            .child(
                div()
                    .pb_2()
                    .child(div().text_color(rgb(MUTED)).child(arguments.action))
                    .children(arguments.fields.into_iter().map(|field| {
                        div()
                            .pb_1()
                            .child(div().text_color(rgb(MUTED)).child(field.label))
                            .child(section_text(&field.value))
                    })),
            )
            .when_some(output, |s, [stdout, stderr]| {
                s.child(section("Live stdout · tail", stdout))
                    .when(!stderr.is_empty(), |s| {
                        s.child(section("Live stderr · tail", stderr))
                    })
            })
            .when_some(tool.diff.as_deref(), |s, diff| {
                s.child(div().text_color(rgb(MUTED)).child("Changes"))
                    .children(diff.lines().map(|line| {
                        let (color, background) = match line.as_bytes().first() {
                            Some(b'+') => (0xa6e3a1, 0x21392d),
                            Some(b'-') => (0xf4a6a6, 0x41282d),
                            _ => (TEXT, RAISED),
                        };
                        div()
                            .px_1()
                            .text_color(rgb(color))
                            .bg(rgb(background))
                            .child(line.to_owned())
                    }))
            })
            .when_some(result, |s, result| s.child(section("Result", &result)))
            .when(tool.result.is_none() && output.is_none(), |s| {
                s.child(div().text_color(rgb(MUTED)).child("No output recorded yet"))
            })
    }
}

fn section_text(text: &str) -> Div {
    div()
        .children(
            text.lines()
                .take(1200)
                .map(|line| div().child(line.to_owned())),
        )
        .when(text.lines().nth(1200).is_some(), |s| s.child("… truncated"))
}

fn section(title: &'static str, text: &str) -> Div {
    div()
        .pb_2()
        .child(div().text_color(rgb(MUTED)).child(title))
        .child(section_text(text))
}
