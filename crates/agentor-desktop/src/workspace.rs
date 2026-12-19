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
    Disableable, IconName,
    resizable::{ResizableState, h_resizable, resizable_panel},
};

pub enum Event {
    PickProject,
    SelectAgent(crate::agent_chat::Key),
    CloseAgent(crate::agent_chat::Key),
    MainChat,
    ToggleSidebar,
    ToggleNotifications,
    OpenSession(i64),
    ContinueSession(i64),
    Activity(bool),
    Resize {
        left: Option<f32>,
        right: Option<f32>,
    },
}
pub struct Panel {
    pub project: String,
    pub layout: Layout,
    pub notification: Option<agentor_desktop_model::notifications::Banner>,
    pub error: Option<String>,
    pub notice: Option<String>,
    pub show_dialog: bool,
}
pub struct Workspace {
    pub panel: Panel,
    pub sessions: Entity<Sessions>,
    pub composer: Entity<Composer>,
    pub conversation: Entity<Conversation>,
    pub inspector: Entity<Inspector>,
    pub preview: Option<(i64, Entity<crate::saved_history::SavedHistory>)>,
    pub preview_pending: bool,
    pub agent_tabs: Vec<(crate::agent_chat::Key, Entity<crate::agent_chat::Chat>)>,
    pub active_agent: Option<crate::agent_chat::Key>,
}
impl EventEmitter<Event> for Workspace {}
impl Workspace {
    fn center(&self, cx: &Context<Self>) -> Div {
        let mut center = div()
            .debug_selector(|| "chat-column".into())
            .size_full()
            .min_w_0()
            .overflow_hidden()
            .flex()
            .flex_col()
            .bg(rgb(CANVAS))
            .child(Sessions::tabs(&self.sessions, cx));
        if !self.agent_tabs.is_empty() {
            center = center.child(
                row(TAB)
                    .id("agent-tabs")
                    .overflow_x_scroll()
                    .child(
                        div()
                            .id("main-chat")
                            .cursor_pointer()
                            .px_2()
                            .child("Main chat")
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(Event::MainChat))),
                    )
                    .children(self.agent_tabs.iter().map(|(key, _)| {
                        let select = key.clone();
                        let close = key.clone();
                        row(TAB)
                            .id(SharedString::from(format!(
                                "agent-{}-{}",
                                key.owner, key.id
                            )))
                            .w(px(190.))
                            .flex_shrink_0()
                            .px_2()
                            .when(self.active_agent.as_ref() == Some(key), |s| {
                                s.bg(rgb(SELECTED))
                            })
                            .child(
                                div()
                                    .id("select")
                                    .cursor_pointer()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .child(key.id.clone())
                                    .on_click(cx.listener(move |_, _, _, cx| {
                                        cx.emit(Event::SelectAgent(select.clone()))
                                    })),
                            )
                            .child(
                                control("Close agent tab", IconName::Close, false)
                                    .flex_shrink_0()
                                    .on_click(cx.listener(move |_, _, _, cx| {
                                        cx.emit(Event::CloseAgent(close.clone()))
                                    })),
                            )
                    })),
            );
        }

        if let Some(notice) = &self.panel.notice {
            center = center.child(
                div()
                    .id("session-notice")
                    .max_h(px(120.))
                    .overflow_y_scroll()
                    .p_2()
                    .child(notice.clone()),
            );
        }
        if let Some(error) = &self.panel.error {
            center = center.child(
                div()
                    .id("session-error")
                    .max_h(px(72.))
                    .overflow_y_scroll()
                    .p_2()
                    .text_color(rgb(AMBER))
                    .child(error.clone()),
            );
        }
        if let Some((_, chat)) = self
            .agent_tabs
            .iter()
            .find(|(key, _)| self.active_agent.as_ref() == Some(key))
        {
            return center.child(chat.clone());
        }
        if let Some((number, history)) = &self.preview {
            let number = *number;
            return center
                .child(
                    row(38.)
                        .px_3()
                        .justify_between()
                        .child(format!("Saved history #{number} · messages only"))
                        .child(
                            gpui_component::button::Button::new("continue-session")
                                .label(if self.preview_pending {
                                    "Opening…"
                                } else {
                                    "Continue session"
                                })
                                .disabled(self.preview_pending)
                                .on_click(cx.listener(move |_, _, _, cx| {
                                    cx.emit(Event::ContinueSession(number))
                                })),
                        ),
                )
                .child(div().flex_1().min_h_0().child(history.clone()));
        }
        if !self.panel.show_dialog {
            return center
                .child(div().p_3().child("Open a project or select a session"))
                .children(self.inspector.read(cx).decisions());
        }
        center.child(
            div()
                .flex_1()
                .min_h_0()
                .w_full()
                .min_w_0()
                .flex()
                .justify_center()
                .child(
                    div()
                        .w_full()
                        .min_w_0()
                        .max_w(px(COLUMN + 32.))
                        .flex()
                        .flex_col()
                        .child(self.conversation.clone())
                        .children(self.inspector.read(cx).decisions())
                        .child(self.composer.clone()),
                ),
        )
    }
}
impl Render for Workspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let layout = &self.panel.layout;
        let right = self.preview.is_none()
            && layout
                .activity
                .unwrap_or(window.viewport_size().width >= px(1160.));
        let widths = layout.fit(f32::from(window.viewport_size().width) - RAIL, right);
        let rail = div()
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
            )
            .child(div().flex_1())
            .pb_2()
            .child(
                control("Settings", IconName::Settings, false).on_click(|_, w, cx| {
                    w.dispatch_action(Box::new(crate::commands::ShowSettings), cx)
                }),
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
        // GPUI keeps panel sizes across frames, including after a window resize.
        let available = window.viewport_size().width - px(RAIL);
        let left_min = if layout.sidebar { 160. } else { 0. };
        let right_min = if right { 210. } else { 0. };
        let chat_min = px(crate::layout::MIN_CHAT);
        let chat_max = (available - px(left_min + right_min)).max(chat_min);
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
                    .size(px(widths.0))
                    .size_range(
                        px(160.)..(available - chat_min - px(right_min)).clamp(px(160.), px(440.)),
                    )
                    .child(self.sessions.clone()),
            )
            .child(
                resizable_panel()
                    .size_range(chat_min..chat_max)
                    .child(self.center(cx)),
            )
            .child(
                resizable_panel()
                    .visible(right)
                    .size(px(widths.1))
                    .size_range(
                        px(210.)..(available - chat_min - px(left_min)).clamp(px(210.), px(600.)),
                    )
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
            .children(self.panel.notification.map(|banner| {
                crate::notification::bar(
                    banner,
                    cx.listener(move |_, _, _, cx| cx.emit(Event::OpenSession(banner.number))),
                )
            }))
    }
}
