//! Window layout only. The coordinator wires typed events to the application.
use crate::{
    agent_chat::{Chat, Key},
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
    ShowMainChat,
    ReviewAgent(Key),
    SelectAgent(crate::agent_chat::Key),
    CloseAgent(crate::agent_chat::Key),
    ToggleSidebar,
    OpenSession(i64),
    DismissNotification(i64),
    Activity(bool),
    Resize {
        left: Option<f32>,
        right: Option<f32>,
    },
}
pub struct Panel {
    pub project: String,
    pub attention: Vec<agentor_desktop_model::notifications::Attention>,
    pub layout: Layout,
    pub notification: Option<(agentor_desktop_model::notifications::Banner, Option<String>)>,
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
    pub agent_tabs: Vec<(crate::agent_chat::Key, Entity<crate::agent_chat::Chat>)>,
    pub active_agent: Option<crate::agent_chat::Key>,
}
impl EventEmitter<Event> for Workspace {}
impl Workspace {
    pub(crate) fn center(&self, cx: &Context<Self>) -> Div {
        let current = self.sessions.read(cx).current();
        let list: Vec<_> = self
            .agent_tabs
            .iter()
            .filter(|(key, _)| Some(key.owner) == current)
            .cloned()
            .collect();
        let active = self.active_agent.clone();
        let tabs_host = cx.weak_entity();
        let mut center = div()
            .debug_selector(|| "chat-column".into())
            .size_full()
            .min_w_0()
            .overflow_hidden()
            .flex()
            .flex_col()
            .bg(canvas_bg())
            .when(!list.is_empty(), |center| {
                center.child(Sessions::agent_tabs(
                    &self.sessions,
                    cx,
                    list.len(),
                    Some(main_chat_tab(active.is_none(), &tabs_host)),
                    move |i, cx| match list.get(i) {
                        Some((key, chat)) => {
                            agent_tab(key, chat.read(cx), active.as_ref() == Some(key), &tabs_host)
                        }
                        None => div().into_any_element(),
                    },
                ))
            });
        if let Some((key, chat)) = self
            .agent_tabs
            .iter()
            .find(|(key, _)| self.active_agent.as_ref() == Some(key))
        {
            let owner = key.owner;
            let title = self.sessions.read(cx).title(owner);
            let parent = title.map_or_else(
                || format!("Parent session #{owner}"),
                |title| format!("Parent session #{owner} · {title}"),
            );
            let status = chat.read(cx).status();
            let color = chat.read(cx).status_color();
            return center
                .child(
                    div()
                        .debug_selector(|| "worker-header".into())
                        .p_2()
                        .bg(rgb(PANEL))
                        .border_b_1()
                        .border_color(rgb(EDGE))
                        .child(
                            row(24.)
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .child(format!("Subagent · {}", key.id)),
                                )
                                .child(div().flex_shrink_0().text_color(rgb(color)).child(status)),
                        )
                        .child(
                            div()
                                .id("parent-session")
                                .debug_selector(|| "worker-parent".into())
                                .truncate()
                                .text_color(rgb(MUTED))
                                .when(title.is_some(), |s| {
                                    s.cursor_pointer().text_color(rgb(ACCENT)).on_click(
                                        cx.listener(move |_, _, _, cx| {
                                            cx.emit(Event::OpenSession(owner))
                                        }),
                                    )
                                })
                                .child(parent),
                        ),
                )
                .child(
                    div()
                        .flex_1()
                        .min_h_0()
                        .flex()
                        .justify_center()
                        .child(chat.clone()),
                );
        }

        let pending = self
            .panel
            .attention
            .iter()
            .filter(|r| Some(r.owner) == current);
        if pending.clone().next().is_some() {
            center = center.child(
                div()
                    .id("agent-requests")
                    .max_h(px(112.))
                    .overflow_y_scroll()
                    .px_2()
                    .children(pending.enumerate().map(|(i, r)| {
                        let key = Key {
                            owner: r.owner,
                            id: r.agent.clone(),
                        };
                        row(34.)
                            .id(("review-agent", i))
                            .cursor_pointer()
                            .px_2()
                            .rounded(px(6.))
                            .bg(rgba(0xffbe4412))
                            .hover(|s| s.bg(rgba(0xffbe4422)))
                            .text_color(rgb(AMBER))
                            .child(icon(IconName::TriangleAlert))
                            .child(div().max_w(relative(0.4)).truncate().child(format!(
                                "{} · {}",
                                r.agent,
                                if r.permission { "Approval" } else { "Question" }
                            )))
                            .child(
                                div()
                                    .min_w_0()
                                    .flex_1()
                                    .truncate()
                                    .text_color(rgb(TEXT))
                                    .child(r.text.clone()),
                            )
                            .child(icon(IconName::ChevronRight))
                            .on_click(cx.listener(move |_, _, _, cx| {
                                cx.emit(Event::ReviewAgent(key.clone()))
                            }))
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

fn tab(selected: bool) -> Div {
    row(TAB)
        .px(px(8.))
        .rounded(px(7.))
        .text_size(px(12.))
        .text_color(rgb(MUTED))
        .when(selected, |s| {
            s.bg(rgba(0x4baaff22))
                .text_color(rgb(ACCENT))
                .font_weight(FontWeight::SEMIBOLD)
        })
        .when(!selected, |s| {
            s.hover(|s| s.bg(rgba(0xffffff0c)).text_color(rgb(TEXT)))
        })
}
fn worker_icon(chat: &Chat) -> Div {
    let slot = div()
        .flex()
        .items_center()
        .justify_center()
        .size(px(15.))
        .text_color(rgb(chat.status_color()));
    if chat.needs_attention() {
        slot.text_color(rgb(AMBER))
            .child(icon(IconName::TriangleAlert))
    } else if chat.busy() {
        slot.child(crate::spinner::running(ACCENT))
    } else {
        slot.child(icon(IconName::Bot))
    }
}
fn main_chat_tab(selected: bool, host: &WeakEntity<Workspace>) -> AnyElement {
    let click_host = host.clone();
    let key_host = host.clone();
    tab(selected)
        .id("main-chat-tab")
        .debug_selector(|| "main-chat-tab".into())
        .w(px(110.))
        .flex_shrink_0()
        .child(icon(IconName::Bot))
        .child(
            div()
                .id("select")
                .focusable()
                .tab_index(0)
                .cursor_pointer()
                .flex_1()
                .border_1()
                .border_color(transparent_black())
                .focus(|s| s.border_color(rgb(ACCENT)))
                .child("Main chat")
                .on_click(move |_, _, cx| {
                    let _ = click_host.update(cx, |_, cx| cx.emit(Event::ShowMainChat));
                })
                .on_key_down(move |key, _, cx| {
                    if key.keystroke.key == "enter" {
                        let _ = key_host.update(cx, |_, cx| cx.emit(Event::ShowMainChat));
                        cx.stop_propagation();
                    }
                }),
        )
        .into_any_element()
}

fn agent_tab(key: &Key, chat: &Chat, selected: bool, host: &WeakEntity<Workspace>) -> AnyElement {
    let select = key.clone();
    let on_key = key.clone();
    let close = key.clone();
    let (click_host, key_host, close_host) = (host.clone(), host.clone(), host.clone());
    tab(selected)
        .w_full()
        .id(SharedString::from(format!(
            "agent-{}-{}",
            key.owner, key.id
        )))
        .debug_selector(|| format!("worker-tab-{}-{}", key.owner, key.id))
        .child(worker_icon(chat))
        .child(
            div()
                .id("select")
                .focusable()
                .tab_index(0)
                .cursor_pointer()
                .flex_1()
                .min_w_0()
                .truncate()
                .border_1()
                .border_color(transparent_black())
                .focus(|s| s.border_color(rgb(ACCENT)))
                .child(key.id.clone())
                .on_key_down(move |key, _, cx| {
                    if key.keystroke.key == "enter" {
                        let _ = key_host
                            .update(cx, |_, cx| cx.emit(Event::SelectAgent(on_key.clone())));
                        cx.stop_propagation();
                    }
                })
                .on_click(move |_, _, cx| {
                    let _ =
                        click_host.update(cx, |_, cx| cx.emit(Event::SelectAgent(select.clone())));
                }),
        )
        .child(
            control("Close tab (subagent keeps running)", IconName::Close, false).on_click(
                move |_, _, cx| {
                    let _ =
                        close_host.update(cx, |_, cx| cx.emit(Event::CloseAgent(close.clone())));
                },
            ),
        )
        .into_any_element()
}

impl Render for Workspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let layout = &self.panel.layout;
        let right = layout
            .activity
            .unwrap_or(window.viewport_size().width >= px(1160.));
        let available = window.viewport_size().width;
        let widths = layout.fit(f32::from(available), right);
        let inspector = self
            .agent_tabs
            .iter()
            .find(|(key, _)| self.active_agent.as_ref() == Some(key))
            .map_or_else(
                || self.inspector.clone(),
                |(_, chat)| chat.read(cx).inspector(),
            );
        let activity = div()
            .debug_selector(|| "activity-panel".into())
            .size_full()
            .when(!GLASS, |v| v.border_l_1().border_color(edge_color()))
            .child(
                row(HEADER)
                    .px(px(10.))
                    .child(icon(IconName::SquareTerminal))
                    .child(heading().child("Activity")),
            )
            .flex()
            .flex_col()
            .child(inspector);
        // Keep the splitter state across session changes, but refit from the
        // saved widths when the available space or visible panels change.
        let visibility = match (layout.sidebar, right) {
            (true, true) => "workspace-both",
            (true, false) => "workspace-projects",
            (false, true) => "workspace-activity",
            (false, false) => "workspace-chat",
        };
        let split_id = (visibility, f32::from(available).to_bits());
        let left_min = if layout.sidebar { 160. } else { 0. };
        let right_min = if right { 210. } else { 0. };
        let chat_min = px(crate::layout::MIN_CHAT);
        let chat_max = (available - px(left_min + right_min)).max(chat_min);
        // `children` replaces the group's list; build the visible sequence once.
        let left_panel = layout.sidebar.then(|| {
            resizable_panel()
                .size(px(widths.0))
                .size_range(
                    px(160.)..(available - chat_min - px(right_min)).clamp(px(160.), px(440.)),
                )
                .child(self.sessions.clone())
        });
        let chat_panel = resizable_panel()
            .size((available - px(widths.0 + widths.1)).max(chat_min))
            .size_range(chat_min..chat_max)
            .child(self.center(cx));
        let right_panel = right.then(|| {
            resizable_panel()
                .size(px(widths.1))
                .size_range(
                    px(210.)..(available - chat_min - px(left_min)).clamp(px(210.), px(600.)),
                )
                .child(activity)
        });
        let panels = h_resizable(split_id)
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
            // GPUI includes every child in its resize calculations. Supply
            // only visible panels, with initial widths that fill the row.
            .children(
                left_panel
                    .into_iter()
                    .chain([chat_panel])
                    .chain(right_panel),
            );
        div()
            .size_full()
            .relative()
            .flex()
            .flex_col()
            .font_family("IBM Plex Sans")
            .text_size(px(12.))
            .line_height(px(16.))
            .text_color(rgb(TEXT))
            .child(chrome::title(
                layout.sidebar,
                right,
                cx.listener(|_, _, _, cx| cx.emit(Event::ToggleSidebar)),
                cx.listener(move |_, _, _, cx| cx.emit(Event::Activity(!right))),
            ))
            .child(div().min_w_0().min_h_0().flex_1().child(panels))
            .children(self.panel.notification.as_ref().map(|(banner, title)| {
                let number = banner.number;
                // Keep the toast out of panel layout and away from the composer.
                div()
                    .absolute()
                    .top(px(HEADER + 12.))
                    .right(px(12.))
                    .w(px(420.))
                    .max_w((window.viewport_size().width - px(24.)).max(px(0.)))
                    .child(crate::notification::card(
                        *banner,
                        title.as_deref(),
                        cx.listener(move |_, _, _, cx| cx.emit(Event::OpenSession(number))),
                        cx.listener(move |_, _, _, cx| cx.emit(Event::DismissNotification(number))),
                    ))
            }))
    }
}
