//! Window layout only. The coordinator wires typed events to the application.
use crate::{
    chrome,
    composer::Composer,
    conversation::Conversation,
    inspector::Inspector,
    layout::Layout,
    sessions::Sessions,
    theme::*,
    ui::{control, icon},
};

use gpui::{prelude::*, *};
use gpui_component::{
    IconName,
    resizable::{ResizableState, h_resizable, resizable_panel},
};

pub enum Event {
    PickProject,
    ToggleSidebar,
    Activity(bool),
    Resize {
        left: Option<f32>,
        right: Option<f32>,
    },
}
pub struct Panel {
    pub project: String,
    pub layout: Layout,
    pub label: &'static str,
    pub attention: bool,
    pub error: Option<String>,
    pub show_dialog: bool,
}
pub struct Workspace {
    pub panel: Panel,
    pub sessions: Entity<Sessions>,
    pub composer: Entity<Composer>,
    pub conversation: Entity<Conversation>,
    pub inspector: Entity<Inspector>,
}
impl EventEmitter<Event> for Workspace {}
impl Workspace {
    fn center(&self, cx: &Context<Self>) -> Div {
        let mut center = div()
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(CANVAS))
            .child(Sessions::tabs(&self.sessions, cx));

        center = center.children(Sessions::editor(&self.sessions, cx));
        if let Some(error) = &self.panel.error {
            center = center.child(div().p_3().text_color(rgb(AMBER)).child(error.clone()));
        }
        if !self.panel.show_dialog {
            return center.child(div().p_3().child("Open a project or select a session"));
        }
        center.child(Sessions::toolbar(&self.sessions, cx)).child(
            div().flex_1().min_h_0().flex().justify_center().child(
                div()
                    .w_full()
                    .max_w(px(COLUMN + 32.))
                    .flex()
                    .flex_col()
                    .child(self.conversation.clone())
                    .child(self.composer.clone()),
            ),
        )
    }
}
impl Render for Workspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let layout = &self.panel.layout;
        let right = layout
            .activity
            .unwrap_or(window.bounds().size.width >= px(1160.));
        let rail = div()
            .when(!right && self.panel.attention, |s| {
                s.child(
                    control("Pending decisions", IconName::SquareTerminal, true)
                        .on_click(cx.listener(|_, _, _, cx| cx.emit(Event::Activity(true)))),
                )
            })
            .w(px(RAIL))
            .flex_shrink_0()
            .pt(px(10.))
            .flex()
            .flex_col()
            .items_center()
            .gap(px(8.))
            .border_r_1()
            .border_color(rgb(EDGE))
            .child(
                control("Toggle sessions", IconName::FolderOpen, layout.sidebar)
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(Event::ToggleSidebar))),
            )
            .child(
                control("Open project", IconName::Plus, false)
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(Event::PickProject))),
            );
        let activity = div()
            .size_full()
            .border_l_1()
            .border_color(rgb(EDGE))
            .child(
                row(TAB)
                    .px(px(10.))
                    .border_b_1()
                    .border_color(rgb(EDGE))
                    .child(icon(IconName::SquareTerminal))
                    .child("Activity")
                    .child(div().flex_1())
                    .child(
                        control("Close activity", IconName::Close, false)
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(Event::Activity(false)))),
                    ),
            )
            .flex()
            .flex_col()
            .child(self.inspector.clone());
        let panels = h_resizable("workspace")
            .on_resize(
                cx.listener(move |this, entity: &Entity<ResizableState>, _, cx| {
                    let sizes = entity.read(cx).sizes();
                    cx.emit(Event::Resize {
                        left: sizes
                            .first()
                            .filter(|_| this.panel.layout.sidebar)
                            .map(|s| f32::from(*s)),
                        right: sizes.last().filter(|_| right).map(|s| f32::from(*s)),
                    });
                }),
            )
            .child(
                resizable_panel()
                    .visible(layout.sidebar)
                    .size(px(layout.left))
                    .size_range(px(160.)..px(440.))
                    .child(self.sessions.clone()),
            )
            .child(
                resizable_panel()
                    .size_range(px(300.)..px(10000.))
                    .child(self.center(cx)),
            )
            .child(
                resizable_panel()
                    .visible(right)
                    .size(px(layout.right))
                    .size_range(px(210.)..px(600.))
                    .child(activity),
            );
        div()
            .size_full()
            .flex()
            .flex_col()
            .font_family("IBM Plex Sans")
            .text_size(px(12.))
            .line_height(px(16.))
            .text_color(rgb(TEXT))
            .bg(rgb(PANEL))
            .child(chrome::title(
                right,
                cx.listener(move |_, _, _, cx| cx.emit(Event::Activity(!right))),
            ))
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .child(rail)
                    .child(div().min_w_0().flex_1().child(panels)),
            )
            .child(chrome::status(&self.panel.project, self.panel.label))
    }
}
