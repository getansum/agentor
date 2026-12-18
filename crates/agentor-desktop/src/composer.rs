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
pub use model::{Event, Props};
use model::{Picker, ViewModel};
use std::collections::HashMap;

pub struct Composer {
    vm: ViewModel,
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
        if let Some(sent) = self.vm.sync(props)
            && let Some(input) = self.drafts.get(&sent.session)
            && input.read(cx).value().as_ref() == sent.text
        {
            input.update(cx, |input, cx| input.set_value("", window, cx));
        }
        cx.notify();
    }

    #[cfg(test)]
    pub fn focus(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.input.update(cx, |input, cx| input.focus(window, cx));
    }

    fn submit(&mut self, button: bool, cx: &mut Context<Self>) {
        if let Some(event) = self.vm.submit(&self.input.read(cx).value(), button) {
            cx.emit(event);
            cx.notify();
        }
    }

    fn choose_images(&mut self, _: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        let Some(n) = self.vm.props.current else {
            return;
        };
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("Attach images".into()),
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
        if let Some(n) = self.vm.props.current
            && let Some(item) = cx.read_from_clipboard()
            && let Some(ClipboardEntry::Image(image)) = item.entries().first()
        {
            cx.stop_propagation();
            self.vm
                .attach(n, [Attachment::Clipboard(image.bytes().into())]);
            cx.notify();
        }
    }

    fn selector(&self, id: &'static str, kind: Picker, cx: &Context<Self>) -> impl IntoElement {
        let (label, _) = kind.options(&self.vm.props);
        row(CONTROL)
            .id(id)
            .flex_shrink()
            .min_w_0()
            .cursor_pointer()
            .rounded(px(4.))
            .px(px(4.))
            .when(self.vm.picker == Some(kind), |v| v.bg(rgb(SELECTED)))
            .hover(|s| s.bg(rgb(RAISED)))
            .child(icon(IconName::ChevronDown))
            .child(div().truncate().child(label.to_owned()))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.vm.toggle(kind);
                cx.notify();
            }))
    }

    fn menu(&self, kind: Picker, cx: &Context<Self>) -> impl IntoElement {
        let (label, options) = kind.options(&self.vm.props);
        let mut menu = div().id("choices").max_h(px(132.)).overflow_y_scroll();
        for (index, choice) in std::iter::once(None)
            .chain(options.iter().cloned().map(Some))
            .enumerate()
        {
            let name = choice.as_deref().unwrap_or("Use configured default");
            menu = menu.child(
                div()
                    .id(("choice", index))
                    .px_2()
                    .py_1()
                    .cursor_pointer()
                    .when(label == name, |v| v.bg(rgb(SELECTED)))
                    .hover(|s| s.bg(rgb(RAISED)))
                    .child(name.to_owned())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(event) = this.vm.choose(choice.clone()) {
                            cx.emit(event);
                            cx.notify();
                        }
                    })),
            );
        }
        menu
    }

    fn files(&self, cx: &Context<Self>) -> impl IntoElement {
        let mut files = row(SESSION).id("files").overflow_x_scroll();
        for (index, file) in self.vm.attachments().iter().enumerate() {
            let name = model::attachment_label(file);
            files =
                files.child(
                    row(CONTROL)
                        .id(("file", index))
                        .bg(rgb(RAISED))
                        .child(name)
                        .child(control("Remove image", IconName::Close, false).on_click(
                            cx.listener(move |this, _, _, cx| {
                                this.vm.remove(index);
                                cx.notify();
                            }),
                        )),
                );
        }
        files
    }
}

impl Render for Composer {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let enabled = self.vm.enabled(&self.input.read(cx).value());
        let panel = div()
            .flex()
            .flex_col()
            .flex_shrink_0()
            .mx(px(16.))
            .px(px(8.))
            .py(px(4.))
            .rounded(px(5.))
            .bg(rgb(PANEL))
            .border_1()
            .border_color(rgb(EDGE))
            .when_some(self.vm.picker, |v, kind| v.child(self.menu(kind, cx)))
            .when(!self.vm.attachments().is_empty(), |v| {
                v.child(self.files(cx))
            })
            .child(
                div()
                    .id("prompt")
                    .capture_action(cx.listener(
                        |this, enter: &gpui_component::input::Enter, _, cx| {
                            if !enter.secondary {
                                cx.stop_propagation();
                                this.submit(false, cx);
                            }
                        },
                    ))
                    .capture_action(cx.listener(Self::paste))
                    .child(Input::new(&self.input).appearance(false).w_full()),
            )
            .child(
                row(CONTROL)
                    .w_full()
                    .child(
                        control("Attach images", IconName::Plus, false)
                            .on_click(cx.listener(Self::choose_images)),
                    )
                    .child(self.vm.props.mode.clone())
                    .child(self.selector("model", Picker::Model, cx))
                    .child(self.selector("profile", Picker::Profile, cx))
                    .child(div().flex_1())
                    .child(
                        send(self.vm.props.busy, enabled)
                            .on_click(cx.listener(|this, _, _, cx| this.submit(true, cx))),
                    ),
            );
        div()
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
                        v.child("Shift+Enter for a new line")
                    }),
            )
    }
}
