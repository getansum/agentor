//! Read-only conversation view. Selection, scrolling and clipboard actions stay local.
mod model;
#[cfg(test)]
mod tests;

use crate::{
    theme::{EDGE, row},
    ui::{control, icon},
};
use agentor_protocol::SessionSnapshot;
use gpui::{prelude::*, *};
use gpui_component::{IconName, text::TextView};
use model::{Role, Row, ViewModel};

#[derive(Default)]
pub struct Conversation {
    vm: ViewModel,
    scroll: ScrollHandle,
}

impl Conversation {
    /// Replace the transcript. Set `submitted` on acknowledgement of a local submission.
    pub fn sync(
        &mut self,
        session: Option<i64>,
        snapshot: Option<SessionSnapshot>,
        submitted: bool,
        cx: &mut Context<Self>,
    ) {
        let distance = self.scroll.max_offset().height + self.scroll.offset().y;
        if self.vm.sync(session, snapshot, submitted, distance.into()) {
            self.scroll.scroll_to_bottom();
        }
        cx.notify();
    }
}

impl Render for Conversation {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut list = div()
            .id(("conversation", self.vm.session.unwrap_or_default() as usize))
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .px(px(16.))
            .text_size(px(15.))
            .line_height(px(22.));
        for item in &self.vm.rows {
            list = match item {
                Row::Message(index, role, text) => {
                    list.child(message(*index, role, text.clone().into(), window, cx))
                }
                Row::OptionLabel(label) => list.child(label.clone()),
            };
        }
        list
    }
}

fn copy_button(label: &'static str, text: SharedString) -> impl IntoElement {
    control(label, IconName::Copy, false).on_click(move |_, _, cx| {
        cx.write_to_clipboard(ClipboardItem::new_string(text.to_string()))
    })
}

fn message(
    index: usize,
    role: &Role,
    source: SharedString,
    window: &mut Window,
    cx: &mut App,
) -> impl IntoElement {
    let (name, glyph) = model::author(role);
    let body = TextView::markdown(("body", index), source.clone(), window, cx)
        .selectable(true)
        .code_block_actions(|block, _, _| copy_button("Copy code", block.code()));
    div()
        .id(("message", index))
        .py_3()
        .border_b_1()
        .border_color(rgb(EDGE))
        .child(
            row(24.)
                .mb_2()
                .child(icon(glyph))
                .child(name)
                .child(div().flex_1())
                .child(copy_button("Copy message", source)),
        )
        .child(body)
}
