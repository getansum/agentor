use super::*;
use crate::theme::DIM;
use agentor_desktop_model::{
    activity::Status,
    conversation::Tool,
    tool_detail::{Strip, Summary},
};

fn glyph(name: &str) -> IconName {
    match name {
        "shell" | "exec" => IconName::SquareTerminal,
        "read" | "read_batch" | "skill_read" => IconName::BookOpen,
        "grep" | "glob" | "symbols" | "references" | "definitions" | "semantic_search"
        | "memory_search" | "tool_search" => IconName::Search,
        "web_fetch" | "web_search" | "web_download" => IconName::Globe,
        "github_search_repos" => IconName::GitHub,
        "edit" | "apply_patch" | "write" | "move" | "delete" | "view_image" => IconName::File,
        "mkdir" | "project_map" => IconName::Folder,
        n if n.starts_with("process_") => IconName::SquareTerminal,
        n if n.starts_with("team_") || n.starts_with("agent_") || n == "question" => IconName::Bot,
        n if n.starts_with("git_") => IconName::FolderOpen,
        _ => IconName::Settings2,
    }
}

fn line() -> Div {
    div()
        .flex()
        .items_center()
        .min_w_0()
        .gap_2()
        .px_2()
        .py(px(3.))
        .rounded(px(6.))
        .text_size(px(13.))
        .line_height(px(18.))
        .text_color(rgb(DIM))
        .cursor_pointer()
        .hover(|s| s.bg(rgba(0xffffff0c)))
}

fn disclosure(open: bool) -> Div {
    div()
        .flex_shrink_0()
        .text_color(rgb(if open { MUTED } else { DIM }))
        .opacity(if open { 1. } else { 0.72 })
        .child(icon(if open {
            IconName::ChevronDown
        } else {
            IconName::ChevronRight
        }))
}

fn result(summary: Summary) -> Div {
    let body = div()
        .flex()
        .gap_1()
        .text_color(rgb(DIM))
        .text_size(px(12.))
        .flex_shrink_0();
    match summary {
        Summary::Text(text) => body.child(text),
        Summary::Changes(added, removed) => body
            .when(added > 0, |s| {
                s.child(div().text_color(rgb(0x89c9a5)).child(format!("+{added}")))
            })
            .when(removed > 0, |s| {
                s.child(div().text_color(rgb(0xf2a3a3)).child(format!("−{removed}")))
            }),
    }
}

impl Conversation {
    pub(super) fn tool_row(
        &self,
        tool: &Tool,
        status: Status,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let seq = tool.key();
        let key = seq.0 as usize;
        let open = self.expanded.contains(&seq);
        let row = Strip::new(&tool.name, &tool.arguments);
        let running = status == Status::Running;
        let color = match status {
            Status::Failed | Status::Stopped => AMBER,
            Status::Running | Status::Queued => ACCENT,
            _ => DIM,
        };
        let (subject, folder) = row.subject_parts(&tool.name);
        let header = line()
            .id(("tool-toggle", key))
            .active(|s| s.bg(rgba(0xffffff14)))
            .debug_selector(|| format!("tool-toggle-{key}"))
            .child(div().flex_shrink_0().text_color(rgb(color)).map(|s| {
                if running {
                    s.child(crate::spinner::running(color))
                } else {
                    s.child(icon(glyph(&tool.name)))
                }
            }))
            .child(
                div()
                    .min_w_0()
                    .max_w(px(176.))
                    .truncate()
                    .text_color(rgb(color))
                    .when(running, |s| s.font_weight(FontWeight::SEMIBOLD))
                    .child(row.action),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .min_w_0()
                    .flex_1()
                    .gap_2()
                    .overflow_hidden()
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_color(rgb(if running || open { TEXT } else { MUTED }))
                            .when(row.command, |s| s.font_family("Lilex").text_size(px(12.)))
                            .when(folder.is_some(), |s| {
                                s.font_weight(FontWeight::MEDIUM)
                                    .flex_shrink_0()
                                    .max_w_full()
                            })
                            .child(subject),
                    )
                    .when_some(folder, |s, path| {
                        s.child(div().min_w_0().truncate().text_size(px(12.)).child(path))
                    }),
            )
            .map(|s| match status {
                Status::Done => s.when_some(tool.summary().and_then(Summary::new), |s, v| {
                    s.child(result(v))
                }),
                Status::Running => s,
                _ => s.child(
                    div()
                        .flex_shrink_0()
                        .text_size(px(12.))
                        .text_color(rgb(color))
                        .child(match status {
                            Status::Failed => "Failed",
                            Status::Stopped => "Stopped",
                            Status::Queued => "Queued",
                            _ => "No result",
                        }),
                ),
            })
            .child(disclosure(open))
            .on_click(cx.listener(move |this, _, _, cx| {
                if !this.expanded.remove(&seq) {
                    this.expanded.insert(seq);
                }
                cx.notify();
            }));
        div()
            .id(("tool-row", key))
            .debug_selector(|| format!("tool-row-{key}"))
            .child(header)
            .when(!tool.images().is_empty(), |s| {
                s.child(images::previews(
                    self.media_root.as_deref(),
                    tool.images(),
                    window,
                    cx,
                ))
            })
            .when(open, |s| s.child(self.tool_detail(tool, running)))
    }

    pub(super) fn read_group(
        &self,
        group: &[Tool],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let seq = group[0].key();
        let key = seq.0 as usize;
        let open = self.expanded_reads.contains(&seq)
            || group.iter().any(|t| self.expanded.contains(&t.key()));
        let names = group
            .iter()
            .take(3)
            .map(|t| Strip::new(&t.name, &t.arguments).subject_parts(&t.name).0)
            .collect::<Vec<_>>()
            .join(", ");
        let keys = group.iter().map(Tool::key).collect::<Vec<_>>();
        div()
            .child(
                line()
                    .id(("read-group", key))
                    .active(|s| s.bg(rgba(0xffffff14)))
                    .debug_selector(|| format!("read-group-{key}"))
                    .child(icon(IconName::BookOpen))
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_color(rgb(MUTED))
                            .child(format!("{} reads", group.len())),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(px(12.))
                            .child(if group.len() > 3 {
                                format!("{names}, …")
                            } else {
                                names
                            }),
                    )
                    .child(disclosure(open))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if open {
                            this.expanded_reads.remove(&seq);
                            for k in &keys {
                                this.expanded.remove(k);
                            }
                        } else {
                            this.expanded_reads.insert(seq);
                        }
                        cx.notify();
                    })),
            )
            .when(open, |s| {
                s.child(
                    div().ml(px(21.)).children(
                        group
                            .iter()
                            .map(|tool| self.tool_row(tool, Status::Done, window, cx)),
                    ),
                )
            })
    }

    /// Provider reasoning, display only. Collapsed to one line until the user
    /// opens it; a block that is still receiving fragments shows a spinner.
    pub(super) fn thinking_block(
        &self,
        entry: &TranscriptEntry,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let seq = entry.seq;
        let key = seq.0 as usize;
        let open = self.expanded.contains(&seq);
        let (text, running) = match &entry.item {
            TranscriptItem::Reasoning { text, running } => (text.as_str(), *running),
            _ => ("", false),
        };
        let preview: String = text
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .unwrap_or("")
            .chars()
            .take(80)
            .collect();
        div()
            .child(
                line()
                    .id(("thinking", key))
                    .active(|s| s.bg(rgba(0xffffff14)))
                    .debug_selector(|| format!("thinking-{key}"))
                    .when_else(
                        running,
                        |s| s.child(crate::spinner::running(MUTED)),
                        |s| s.child(icon(IconName::Info)),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_color(rgb(MUTED))
                            .child(if running { "Thinking…" } else { "Thinking" }),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_size(px(12.))
                            .text_color(rgb(DIM))
                            .child(preview),
                    )
                    .child(disclosure(open))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if !this.expanded.remove(&seq) {
                            this.expanded.insert(seq);
                        }
                        cx.notify();
                    })),
            )
            .when(open, |s| {
                s.child(
                    div()
                        .ml(px(21.))
                        .mr(px(6.))
                        .py_1()
                        .text_size(px(12.5))
                        .text_color(rgb(MUTED))
                        .child(text.to_owned()),
                )
            })
    }
}
