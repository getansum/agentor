//! Read-only journal browser. The runtime supplies bounded pages without a live session.
use crate::{theme::*, ui::icon};
use agentor_protocol::DialogueMessage;
use agentor_runtime::{
    interactive::{DialogueCursor, SavedDialoguePage},
    project_data,
};
use gpui::{prelude::*, *};
use gpui_component::{IconName, Root, text::TextView};
use std::{collections::VecDeque, path::PathBuf};

pub(crate) const PAGE: usize = 128;

pub fn open(directory: PathBuf, number: i64, cx: &mut App) {
    let options = WindowOptions {
        titlebar: Some(TitlebarOptions {
            title: Some(format!("Agentor · Saved history #{number}").into()),
            ..Default::default()
        }),
        ..Default::default()
    };
    if let Err(error) = cx.open_window(options, |window, cx| {
        let view = cx.new(|cx| {
            let mut view = SavedHistory::new(directory, number);
            view.load(true, cx);
            view
        });
        cx.new(|cx| Root::new(view, window, cx))
    }) {
        eprintln!("Saved history: {error}");
        if cx.windows().is_empty() {
            cx.quit();
        }
    }
}

pub(crate) struct SavedHistory {
    directory: PathBuf,
    number: i64,
    messages: VecDeque<DialogueMessage>,
    first_ordinal: usize,
    older: Option<DialogueCursor>,
    scroll: ListState,
    pending: bool,
    error: Option<String>,
}

impl SavedHistory {
    fn new(directory: PathBuf, number: i64) -> Self {
        Self {
            directory,
            number,
            messages: VecDeque::new(),
            first_ordinal: 0,
            older: None,
            scroll: ListState::new(0, ListAlignment::Bottom, px(240.)),
            pending: false,
            error: None,
        }
    }

    pub(crate) fn preview(directory: PathBuf, number: i64, page: &SavedDialoguePage) -> Self {
        let mut view = Self::new(directory, number);
        view.apply(
            SavedDialoguePage {
                messages: page.messages.clone(),
                older: page.older.clone(),
                total: page.total,
            },
            true,
        );
        view
    }

    pub(crate) fn example() -> Self {
        Self::preview(
            PathBuf::new(),
            1,
            &SavedDialoguePage {
                messages: vec![
                    DialogueMessage::User("Where did we leave off?".into()),
                    DialogueMessage::Agent(
                        "The last saved answer is available without opening a live session.".into(),
                    ),
                ],
                older: None,
                total: 2,
            },
        )
    }

    fn load(&mut self, latest: bool, cx: &mut Context<Self>) {
        if self.directory.as_os_str().is_empty()
            || self.pending
            || (!latest && self.older.is_none())
        {
            return;
        }
        self.pending = true;
        self.error = None;
        let directory = self.directory.clone();
        let number = self.number;
        let cursor = if latest { None } else { self.older.clone() };
        let read = cx.background_executor().spawn(async move {
            project_data::saved_dialogue_page(&directory, number, cursor.as_ref(), PAGE)
                .map_err(|error| error.to_string())
        });
        cx.spawn(async move |view, cx| {
            let result = read.await;
            let _ = view.update(cx, |this, cx| {
                this.pending = false;
                match result {
                    Ok(page) => this.apply(page, latest),
                    Err(error) => this.error = Some(error),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn apply(&mut self, page: SavedDialoguePage, latest: bool) {
        if latest {
            self.first_ordinal = page.total - page.messages.len();
            self.messages = page.messages.into();
            self.scroll.reset(self.messages.len());
        } else {
            let count = page.messages.len();
            self.first_ordinal -= count;
            for message in page.messages.into_iter().rev() {
                self.messages.push_front(message);
            }
            self.scroll.splice(0..0, count);
        }
        self.older = page.older;
    }
}

impl Render for SavedHistory {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.older.is_some() && !self.pending && self.error.is_none() {
            let view = cx.weak_entity();
            self.scroll.set_scroll_handler(move |event, _, cx| {
                if event.is_scrolled && event.visible_range.start <= 2 {
                    let view = view.clone();
                    cx.defer(move |cx| {
                        let _ = view.update(cx, |this, cx| {
                            if this.error.is_none() && this.scroll.logical_scroll_top().item_ix <= 2
                            {
                                this.load(false, cx);
                            }
                        });
                    });
                }
            });
        }
        let render_row = cx.processor(|this, index: usize, window, cx| {
            let (author, glyph, text) = match &this.messages[index] {
                DialogueMessage::User(text) => ("You", IconName::User, text),
                DialogueMessage::Agent(text) => ("Agentor", IconName::Bot, text),
            };
            div()
                .w_full()
                .py_2()
                .border_b_1()
                .border_color(rgb(EDGE))
                .child(row(26.).child(icon(glyph)).child(author))
                .child(
                    TextView::markdown(
                        ("saved-message", this.first_ordinal + index),
                        SharedString::from(text.clone()),
                        window,
                        cx,
                    )
                    .w_full()
                    .h_auto()
                    .selectable(true),
                )
                .into_any_element()
        });
        // Keep the toolbar height constant while loading and at the start of history.
        let status = if self.pending {
            "Loading…"
        } else if self.error.is_some() {
            "Could not load history"
        } else if self.older.is_none() {
            "Start of saved history"
        } else {
            "Saved messages · read-only"
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .min_h_0()
            .child(
                row(38.)
                    .px_3()
                    .child(
                        div()
                            .flex_1()
                            .truncate()
                            .child(self.error.clone().unwrap_or_else(|| status.into())),
                    )
                    .when(
                        !self.pending && self.error.is_none() && self.older.is_some(),
                        |bar| {
                            bar.child(
                                div()
                                    .id("older")
                                    .cursor_pointer()
                                    .text_color(rgb(ACCENT))
                                    .child("Load older")
                                    .on_click(cx.listener(|this, _, _, cx| this.load(false, cx))),
                            )
                        },
                    )
                    .when(!self.pending, |bar| {
                        bar.child(
                            div()
                                .id("latest")
                                .cursor_pointer()
                                .text_color(rgb(ACCENT))
                                .child("Reload latest")
                                .on_click(cx.listener(|this, _, _, cx| this.load(true, cx))),
                        )
                    }),
            )
            .child(
                list(self.scroll.clone(), render_row)
                    .flex_1()
                    .min_h_0()
                    .px_3(),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::{
        DialogueMessage, ListAlignment, ListOffset, ListState, PathBuf, SavedDialoguePage,
        SavedHistory, VecDeque, px,
    };

    #[test]
    fn older_page_keeps_order_and_scroll_anchor() {
        let page = |start, end| SavedDialoguePage {
            messages: (start..end)
                .map(|n: usize| DialogueMessage::User(n.to_string()))
                .collect(),
            older: None,
            total: 300,
        };
        let mut view = SavedHistory {
            directory: PathBuf::new(),
            number: 1,
            messages: VecDeque::new(),
            first_ordinal: 0,
            older: None,
            scroll: ListState::new(0, ListAlignment::Bottom, px(120.)),
            pending: false,
            error: None,
        };
        view.apply(page(200, 300), true);
        view.scroll.scroll_to(ListOffset {
            item_ix: 12,
            offset_in_item: px(9.),
        });
        view.apply(page(100, 200), false);
        view.apply(page(0, 100), false);
        let anchor = view.scroll.logical_scroll_top();
        assert_eq!(view.first_ordinal, 0);
        assert_eq!(anchor.item_ix, 212);
        assert_eq!(anchor.offset_in_item, px(9.));
        assert_eq!(view.messages, page(0, 300).messages);
    }
}
