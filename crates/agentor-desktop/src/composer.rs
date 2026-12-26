//! Standalone prompt editor. Each live draft keeps its own cursor and undo history.
mod model;
#[cfg(test)]
mod tests;

use crate::{
    contracts::Attachment,
    theme::*,
    ui::{control, icon, send},
};
use gpui::{prelude::*, *};
use gpui_component::{
    IconName,
    input::{Input, InputEvent, InputState},
};
use model::ViewModel;
pub use model::{Event, Props};
mod selectors;
use selectors::Selectors;
use std::collections::HashMap;

actions!(agentor_composer, [AcceptSuggestion]);

pub fn init(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new(
            "shift-enter",
            gpui_component::input::Enter { secondary: true },
            Some("AgentorComposer"),
        ),
        KeyBinding::new("tab", AcceptSuggestion, Some("AgentorComposer")),
    ]);
}

pub struct Composer {
    vm: ViewModel,
    selectors: Selectors,
    input: Entity<InputState>,
    drafts: HashMap<i64, Entity<InputState>>,
}

impl EventEmitter<Event> for Composer {}

impl Composer {
    pub fn new(props: Props, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let input = Self::editor(window, cx);
        let mut drafts = HashMap::new();
        if let Some(n) = props.current {
            drafts.insert(n, input.clone());
        }
        Self {
            selectors: Selectors::new(&props, window, cx),
            vm: ViewModel::new(props),
            input,
            drafts,
        }
    }

    fn editor(window: &mut Window, cx: &mut Context<Self>) -> Entity<InputState> {
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .auto_grow(1, 6)
                .placeholder("Message Agentor…")
        });
        cx.subscribe(&input, |_, _, _: &InputEvent, cx| cx.notify())
            .detach();
        input
    }

    /// Sync after dispatch too: disabled while queued, still enabled if enqueue failed.
    pub fn sync(&mut self, props: Props, window: &mut Window, cx: &mut Context<Self>) {
        if props.sessions != self.vm.props.sessions {
            self.drafts.retain(|n, _| props.sessions.contains(n));
        }
        if props.current != self.vm.props.current {
            self.input = match props.current {
                Some(n) => self
                    .drafts
                    .entry(n)
                    .or_insert_with(|| Self::editor(window, cx))
                    .clone(),
                None => Self::editor(window, cx),
            };
        }
        self.selectors.sync(&self.vm.props, &props, window, cx);
        if let Some(sent) = self.vm.sync(props)
            && let Some(input) = self.drafts.get(&sent.session)
            && input.read(cx).value().as_ref() == sent.text
        {
            input.update(cx, |input, cx| input.set_value("", window, cx));
        }
        if let Some(unsent) = self.vm.take_unsent() {
            let input = self
                .drafts
                .entry(unsent.session)
                .or_insert_with(|| Self::editor(window, cx))
                .clone();
            let draft = input.read(cx).value();
            // Text typed since then stays, after the message it followed.
            let text = match draft.as_ref() {
                draft if draft == unsent.text => None,
                draft if draft.trim().is_empty() => Some(unsent.text),
                draft => Some(format!("{}\n\n{draft}", unsent.text)),
            };
            if let Some(text) = text {
                input.update(cx, |input, cx| input.set_value(text, window, cx));
            }
        }
        cx.notify();
    }

    pub fn focus(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.input.update(cx, |input, cx| input.focus(window, cx));
    }

    fn submit(&mut self, button: bool, cx: &mut Context<Self>) {
        if let Some(event) = self.vm.submit(&self.input.read(cx).value(), button) {
            cx.emit(event);
        }
        cx.notify();
    }

    fn file_suggestions(&self, cx: &App) -> Vec<String> {
        let input = self.input.read(cx);
        let text = input.value();
        match (
            &self.vm.props.workspace_files,
            agentor_protocol::file_completion::query(&text, input.cursor()),
        ) {
            (Some(files), Some((_, query))) if self.vm.can_attach() && self.vm.props.enabled => {
                agentor_protocol::file_completion::matches(files, query)
            }
            _ => Vec::new(),
        }
    }

    fn accept_file(&mut self, path: String, window: &mut Window, cx: &mut Context<Self>) {
        if !self.vm.can_attach() || !self.vm.props.enabled {
            return;
        }
        let input = self.input.read(cx);
        let mut text = input.value().to_string();
        let Some((range, _)) = agentor_protocol::file_completion::query(&text, input.cursor())
        else {
            return;
        };
        let before = &text[..range.start];
        let position = gpui_component::input::Position::new(
            before.bytes().filter(|&b| b == b'\n').count() as u32,
            before
                .rsplit('\n')
                .next()
                .unwrap_or_default()
                .chars()
                .count() as u32,
        );
        text.replace_range(range, "");
        if let Some(session) = self.vm.props.current {
            self.vm.attach(session, [Attachment::WorkspaceFile(path)]);
            self.input.update(cx, |input, cx| {
                input.set_value(text, window, cx);
                input.set_cursor_position(position, window, cx);
            });
            cx.notify();
        }
    }

    fn complete(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if let Some(path) = self.file_suggestions(cx).into_iter().next() {
            self.accept_file(path, window, cx);
            return true;
        }
        let text = self.input.read(cx).value();
        if let Some(command) = self
            .vm
            .suggestions(&text)
            .find(|command| command.name() != text.trim())
        {
            self.input
                .update(cx, |input, cx| input.set_value(command.name(), window, cx));
            return true;
        }
        false
    }

    fn choose_images(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        let Some(n) = self.vm.props.current else {
            return;
        };
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("Attach files".into()),
        });
        cx.spawn(async move |view, cx| {
            let result = paths.await;
            let _ = view.update(cx, |this, cx| {
                match result {
                    Ok(Ok(Some(files))) => {
                        this.vm.attach(n, files.into_iter().map(Attachment::File))
                    }
                    Ok(Ok(None)) => return,
                    Ok(Err(e)) => this.vm.notice = Some(e.to_string()),
                    Err(e) => this.vm.notice = Some(e.to_string()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn paste(&mut self, _: &gpui_component::input::Paste, _: &mut Window, cx: &mut Context<Self>) {
        if !self.vm.props.attachments_blocked
            && let Some(n) = self.vm.props.current
            && let Some(item) = cx.read_from_clipboard()
            && let Some(ClipboardEntry::Image(image)) = item.entries().first()
        {
            cx.stop_propagation();
            self.vm
                .attach(n, [Attachment::Clipboard(image.bytes().into())]);
            cx.notify();
        }
    }

    fn files(&self, cx: &Context<Self>) -> impl IntoElement {
        let mut files = row(SESSION).id("files").overflow_x_scroll();
        for (index, file) in self.vm.attachments().iter().enumerate() {
            let name = model::attachment_label(file);
            files = files.child(
                row(CONTROL)
                    .id(("file", index))
                    .bg(rgb(RAISED))
                    .child(name)
                    .child(
                        control("Remove attachment", IconName::Close, false).on_click(cx.listener(
                            move |this, _, _, cx| {
                                this.vm.remove(index);
                                cx.notify();
                            },
                        )),
                    ),
            );
        }
        files
    }
}

impl Render for Composer {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let focused = self.input.focus_handle(cx).is_focused(window);
        let text = self.input.read(cx).value();
        let enabled = self.vm.enabled(&text);
        let busy = self.vm.props.busy;
        let compact = self.vm.props.fixed_configuration;
        let can_queue = enabled && self.vm.can_queue(&text);
        let suggestions = self
            .vm
            .suggestions(&text)
            .filter(|_| focused)
            .map(|command| {
                div()
                    .id(command.name())
                    .px_2()
                    .py_1()
                    .rounded(px(4.))
                    .hover(|style| style.bg(rgb(RAISED)))
                    .cursor_pointer()
                    .child(
                        row(CONTROL)
                            .child(command.name())
                            .child(div().text_color(rgb(MUTED)).child(command.description())),
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.input.update(cx, |input, cx| {
                            input.set_value(command.name(), window, cx);
                            input.focus(window, cx);
                        });
                        this.vm.notice = None;
                        cx.notify();
                    }))
            });
        let files = if focused {
            self.file_suggestions(cx)
        } else {
            Vec::new()
        };
        let file_suggestions = (!files.is_empty()).then(|| {
            div()
                .id("file-suggestions")
                .w_full()
                .min_w_0()
                .max_h(px(120.))
                .overflow_y_scroll()
                .mb_1()
                .children(files.into_iter().enumerate().map(|(index, path)| {
                    let (directory, name) = path
                        .rsplit_once(std::path::MAIN_SEPARATOR)
                        .map_or(("", path.as_str()), |(directory, name)| (directory, name));
                    row(24.)
                        .id(("file-suggestion", index))
                        .w_full()
                        .min_w_0()
                        .px_2()
                        .rounded(px(4.))
                        .hover(|style| style.bg(rgb(RAISED)))
                        .cursor_pointer()
                        .child(
                            div()
                                .flex_shrink_0()
                                .text_color(rgb(MUTED))
                                .child(icon(IconName::File)),
                        )
                        .child(
                            div()
                                .debug_selector(|| format!("file-suggestion-name-{index}"))
                                .min_w_0()
                                .flex_1()
                                .truncate()
                                .child(name.to_owned()),
                        )
                        .when(!directory.is_empty(), |row| {
                            row.child(
                                div()
                                    .min_w_0()
                                    .max_w(relative(0.5))
                                    .truncate()
                                    .text_color(rgb(MUTED))
                                    .child(directory.to_owned()),
                            )
                        })
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.accept_file(path.clone(), window, cx)
                        }))
                }))
        });
        let prompt = div()
            .id("prompt")
            .debug_selector(|| "prompt".into())
            .key_context("AgentorComposer")
            .min_w_0()
            .capture_action(cx.listener(
                |this, enter: &gpui_component::input::Enter, window, cx| {
                    cx.stop_propagation();
                    if enter.secondary {
                        this.input
                            .update(cx, |input, cx| input.insert("\n", window, cx));
                    } else if !this.complete(window, cx) {
                        this.submit(false, cx);
                    }
                },
            ))
            .capture_action(cx.listener(|this, _: &AcceptSuggestion, window, cx| {
                if this.complete(window, cx) {
                    cx.stop_propagation();
                }
            }))
            .capture_action(cx.listener(Self::paste))
            .child(Input::new(&self.input).appearance(false).w_full());
        let attach = (!self.vm.props.attachments_blocked).then(|| {
            control("Attach files", IconName::Plus, false)
                .on_click(cx.listener(Self::choose_images))
        });
        let queue = (busy
            && if compact {
                !self.vm.props.send_blocked
            } else {
                can_queue
            })
        .then(|| {
            row(CONTROL)
                .id("queue")
                .debug_selector(|| "queue".into())
                .px_2()
                .rounded(px(4.))
                .bg(rgb(if can_queue { SELECTED } else { RAISED }))
                .text_color(rgb(if can_queue { ACCENT } else { MUTED }))
                .when(can_queue, |v| {
                    v.cursor_pointer()
                        .on_click(cx.listener(|this, _, _, cx| this.submit(false, cx)))
                })
                .child("Queue")
        });
        let submit = div()
            .debug_selector(|| "submit".into())
            .flex_shrink_0()
            .child(
                send(busy, enabled).on_click(cx.listener(|this, _, _, cx| this.submit(true, cx))),
            );
        let content = if compact {
            div()
                .flex()
                .items_end()
                .gap(px(4.))
                .children(attach)
                .child(prompt.flex_1())
                .children(queue)
                .child(submit)
        } else {
            div().flex().flex_col().child(prompt).child(
                row(CONTROL)
                    .w_full()
                    .children(attach)
                    .children(self.selectors.controls(&self.vm.props))
                    .children(queue)
                    .child(submit),
            )
        };
        let panel = div()
            .flex()
            .flex_col()
            .flex_shrink_0()
            .mx(px(16.))
            .px(px(8.))
            .py(px(7.))
            .rounded(px(12.))
            .bg(rgb(0x26272b))
            .shadow_md()
            .border_1()
            .border_color(rgba(0xffffff24))
            .when(focused, |v| v.border_color(rgba(0x4daafcb0)))
            .when(!self.vm.attachments().is_empty(), |v| {
                v.child(self.files(cx))
            })
            .children(suggestions)
            .children(file_suggestions)
            .child(content);
        div()
            .w_full()
            .min_w_0()
            .flex_shrink_0()
            .child(
                div()
                    .on_drop(cx.listener(|this, paths: &ExternalPaths, _, cx| {
                        if let Some(n) = this.vm.props.current {
                            this.vm
                                .attach(n, paths.paths().iter().cloned().map(Attachment::File));
                            cx.notify();
                        }
                    }))
                    .child(panel),
            )
            .child(
                row(CONTROL)
                    .px(px(16.))
                    .text_color(rgb(DIM))
                    .when_some(self.vm.notice.clone(), |v, msg| {
                        v.text_color(rgb(AMBER)).child(msg)
                    })
                    .when(self.vm.notice.is_none(), |v| {
                        v.child(if self.vm.props.commands && !busy {
                            "/ for commands · @ for files · Shift+Enter for a new line"
                        } else if busy && !self.vm.props.send_blocked {
                            "Enter to queue · Shift+Enter for a new line"
                        } else {
                            "Shift+Enter for a new line"
                        })
                    }),
            )
    }
}
