//! Read-only execution inspector. The coordinator handles storage and navigation.
use crate::theme::*;
use agentor_desktop_model::diagnostics::{
    Event,
    browser::{Browser, Query, Reply, Run},
};
use gpui::{prelude::*, *};
use gpui_component::{Selectable, button::Button};

actions!(desktop, [LeaveExecution]);
pub fn init(cx: &mut App) {
    cx.bind_keys([KeyBinding::new(
        "escape",
        LeaveExecution,
        Some("ExecutionInspector"),
    )]);
}

pub enum Intent {
    Back,
    Load(Query),
}
pub struct Execution {
    focus: FocusHandle,
    scroll: ListState,
    model: Browser,
    detail: ScrollHandle,
}
impl EventEmitter<Intent> for Execution {}
impl Execution {
    pub fn new(cx: &mut Context<Self>) -> Self {
        Self {
            focus: cx.focus_handle(),
            model: Browser::default(),
            scroll: ListState::new(0, ListAlignment::Top, px(140.)),
            detail: ScrollHandle::new(),
        }
    }
    pub fn focus(&self, w: &mut Window) {
        w.focus(&self.focus);
    }
    pub fn begin(&mut self, q: Query, cx: &mut Context<Self>) -> u64 {
        let ticket = self.model.begin(q);
        if matches!(q, Query::Runs | Query::Events(_)) {
            self.scroll.reset(0);
        }
        cx.notify();
        ticket
    }
    pub fn finish(&mut self, ticket: u64, result: Option<Reply>, cx: &mut Context<Self>) {
        let content = matches!(
            self.model.pending,
            Some(Query::Content(..) | Query::Compare { .. })
        );
        if self.model.finish(ticket, result) {
            if !content {
                self.scroll.reset(self.model.visible.len());
            }
            self.detail = ScrollHandle::new();
            cx.notify();
        }
    }
    fn rebuild(&mut self, cx: &mut Context<Self>) {
        self.model.rebuild();
        self.scroll.reset(self.model.visible.len());
        cx.notify();
    }
    pub fn example(cx: &mut Context<Self>) -> Self {
        let mut view = Self::new(cx);
        view.model.runs.push(Run {
            id: 1,
            number: 42,
            events: 5,
            has_content: true,
            closed: true,
        });
        view.model.tree = true;
        let ticket = view.begin(Query::Events(1), cx);
        let events = [
            ("operation_started", "turn"),
            ("artifact", "ModelRequest"),
            ("artifact", "ModelRequest"),
            ("request_failed", ""),
            ("operation_closed", ""),
        ]
        .into_iter()
        .enumerate()
        .map(|(i, (name, kind))| Event {
            seq: i as i64,
            operation: 1,
            parent: 0,
            elapsed_us: i as u64 * 314500,
            name: name.into(),
            fields: serde_json::json!({"kind":kind}),
            has_content: matches!(i, 1 | 2),
        })
        .collect();
        view.finish(ticket, Some(Reply::Events(events)), cx);
        view.model.select(Some(1));
        view.model.toggle_baseline();
        view.model.select(Some(2));
        view
    }
    fn event_row(&self, i: usize, cx: &Context<Self>) -> AnyElement {
        let m = &self.model;
        let Some(r) = m.visible.get(i).copied() else {
            return div().into_any_element();
        };
        let e = &m.events[r.index];
        let id = e.operation;
        row(28.)
            .id(("event", r.index))
            .px_2()
            .cursor_pointer()
            .when(m.selected == Some(r.index), |s| s.bg(rgb(SELECTED)))
            .hover(|s| s.bg(rgb(RAISED)))
            .child(
                div()
                    .w(px(98.))
                    .flex_shrink_0()
                    .text_color(rgb(DIM))
                    .child(e.timestamp()),
            )
            .child(div().w(px(r.depth.min(10) as f32 * 12.)))
            .when(r.expandable, |s| {
                s.child(
                    div()
                        .id(("fold", r.index))
                        .px_1()
                        .text_color(rgb(ACCENT))
                        .child(if m.collapsed.contains(&id) {
                            "▶"
                        } else {
                            "▼"
                        })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            if !this.model.collapsed.remove(&id) {
                                this.model.collapsed.insert(id);
                            }
                            this.rebuild(cx);
                        })),
                )
            })
            .child(
                div()
                    .truncate()
                    .text_color(rgb(if e.issue() {
                        AMBER
                    } else if e.has_content {
                        ACCENT
                    } else {
                        TEXT
                    }))
                    .child(if m.baseline().is_some_and(|a| a.seq == e.seq) {
                        format!("A · {}", e.label())
                    } else {
                        e.label()
                    }),
            )
            .on_click(cx.listener(move |this, _, _, cx| {
                this.model.select(Some(r.index));
                this.detail = ScrollHandle::new();
                cx.notify();
            }))
            .into_any_element()
    }
    fn details(&self, cx: &Context<Self>) -> Div {
        let m = &self.model;
        let panel = div()
            .flex()
            .flex_col()
            .gap_2()
            .p_3()
            .flex_1()
            .min_w_0()
            .bg(rgb(PANEL));
        let Some(e) = m.selected.and_then(|i| m.events.get(i)) else {
            return panel
                .text_color(rgb(DIM))
                .child("Select an event to inspect its details.");
        };
        let mut panel =
            panel
                .child(heading().child(e.label()))
                .child(div().text_color(rgb(DIM)).child(format!(
                    "#{} · {} · Operation {} · Parent {}",
                    e.seq,
                    e.timestamp(),
                    e.operation,
                    e.parent
                )));
        let text = if let Some((text, prev, next)) = m.page() {
            let mut bar = row(34.).child(Button::new("hide").label("Hide content").on_click(
                cx.listener(|this, _, _, cx| {
                    this.model.select(this.model.selected);
                    cx.notify();
                }),
            ));
            for (label, enabled, forward) in [("Previous", prev, false), ("Next", next, true)] {
                if enabled {
                    bar = bar.child(Button::new(label).label(label).on_click(cx.listener(
                        move |this, _, _, cx| {
                            this.model.move_page(forward);
                            this.detail = ScrollHandle::new();
                            cx.notify();
                        },
                    )));
                }
            }
            panel = panel.child(bar);
            text.to_owned()
        } else {
            if let Some(q) = m.reveal() {
                panel = panel.child(
                    div()
                        .text_color(rgb(AMBER))
                        .child("Private recording · may contain secrets"),
                );
                if m.pending.is_none() {
                    if let Some(kind) = e.snapshot_kind() {
                        let pinned = m.baseline().is_some_and(|a| a.seq == e.seq);
                        panel = panel.child(
                            Button::new("baseline")
                                .label(if pinned { "Unpin A" } else { "Pin as A" })
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.model.toggle_baseline();
                                    cx.notify();
                                })),
                        );
                        if let Some(query @ Query::Compare { before, after, .. }) = m.comparison() {
                            panel =
                                panel.child(
                                    Button::new("compare")
                                        .label(format!("Compare & reveal #{before} → #{after}"))
                                        .on_click(cx.listener(move |_, _, _, cx| {
                                            cx.emit(Intent::Load(query))
                                        })),
                                );
                        } else if pinned {
                            panel = panel.child(
                                div()
                                    .text_color(rgb(DIM))
                                    .child(format!("Select another {kind} in this run.")),
                            );
                        }
                    }
                    panel = panel.child(
                        Button::new("reveal")
                            .label("Show this content")
                            .on_click(cx.listener(move |_, _, _, cx| cx.emit(Intent::Load(q)))),
                    );
                }
            }
            format!("{:#}", e.fields)
        };
        panel.child(
            div()
                .id("detail")
                .track_scroll(&self.detail)
                .flex_1()
                .min_h_0()
                .overflow_scroll()
                .whitespace_nowrap()
                .child(text),
        )
    }
}
impl Render for Execution {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let m = &self.model;
        let runs = div()
            .id("runs")
            .w(px(154.))
            .flex_shrink_0()
            .bg(rgb(PANEL))
            .overflow_y_scroll()
            .children(m.runs.iter().enumerate().map(|(i, r)| {
                let id = r.id;
                div()
                    .id(("run", i))
                    .p_2()
                    .cursor_pointer()
                    .when(m.run == Some(id), |s| s.bg(rgb(SELECTED)))
                    .hover(|s| s.bg(rgb(RAISED)))
                    .child(format!(
                        "Run {}{}",
                        r.number,
                        if r.has_content { " · Full" } else { "" }
                    ))
                    .child(div().text_color(rgb(DIM)).child(format!(
                        "{} events · {}",
                        r.events,
                        if r.closed { "closed" } else { "open / partial" }
                    )))
                    .on_click(
                        cx.listener(move |_, _, _, cx| cx.emit(Intent::Load(Query::Events(id)))),
                    )
            }));
        let status = if m.pending.is_some() {
            "Loading…"
        } else if let Some(msg) = m.error {
            msg
        } else if m.runs.is_empty() {
            "No recordings"
        } else if m.run.is_none() {
            "Choose a run"
        } else if m.events.is_empty() {
            "No recorded events. Refresh the run list."
        } else if m.visible.is_empty() {
            "No issues found"
        } else {
            ""
        };
        let controls = row(42.)
            .px_2()
            .child(
                Button::new("back")
                    .label("Settings")
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(Intent::Back))),
            )
            .child(heading().child("Execution inspector"))
            .child(div().flex_1())
            .child(
                Button::new("refresh")
                    .label("Refresh runs")
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(Intent::Load(Query::Runs)))),
            );
        let filters = row(40.)
            .px_2()
            .children(
                [("Timeline", false), ("Tree", true)]
                    .into_iter()
                    .map(|(label, tree)| {
                        Button::new(label)
                            .label(label)
                            .selected(m.tree == tree)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if this.model.pending.is_none() {
                                    this.model.tree = tree;
                                    this.rebuild(cx);
                                }
                            }))
                    }),
            )
            .child(
                Button::new("issues")
                    .label("Issues only")
                    .selected(m.issues_only)
                    .on_click(cx.listener(|this, _, _, cx| {
                        if this.model.pending.is_none() {
                            this.model.issues_only = !this.model.issues_only;
                            this.model.collapsed.clear();
                            this.rebuild(cx);
                        }
                    })),
            );
        div()
            .size_full()
            .max_w(px(1280.))
            .max_h(px(880.))
            .bg(rgb(CANVAS))
            .text_size(px(12.))
            .text_color(rgb(TEXT))
            .flex()
            .flex_col()
            .overflow_hidden()
            .track_focus(&self.focus)
            .key_context("ExecutionInspector")
            .on_action(cx.listener(|_, _: &LeaveExecution, _, cx| cx.emit(Intent::Back)))
            .child(controls)
            .child(
                row(24.)
                    .px_3()
                    .text_color(rgb(if m.error.is_some() { AMBER } else { DIM }))
                    .child(if status.is_empty() {
                        "Local diagnostics · all projects"
                    } else {
                        status
                    }),
            )
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .child(runs)
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .child(filters)
                            .child(
                                list(
                                    self.scroll.clone(),
                                    cx.processor(|this, i, _, cx| this.event_row(i, cx)),
                                )
                                .flex_1()
                                .min_h_0(),
                            ),
                    )
                    .child(self.details(cx)),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::{Execution, Intent, Reply, init};
    use gpui::{AppContext, TestAppContext};
    #[gpui::test]
    fn fixture_opens_private_content_only_on_request_and_handles_escape(cx: &mut TestAppContext) {
        use std::cell::Cell;
        use std::rc::Rc;
        cx.update(gpui_component::init);
        cx.update(init);
        let back = Rc::new(Cell::new(false));
        let observed = back.clone();
        let mut fixture = None;
        let (_, window) = cx.add_window_view(|w, cx| {
            let view = cx.new(Execution::example);
            cx.subscribe(&view, move |_, _, intent: &Intent, _| {
                observed.set(matches!(intent, Intent::Back))
            })
            .detach();
            view.read(cx).focus(w);
            fixture = Some(view.clone());
            gpui_component::Root::new(view, w, cx)
        });
        let view = fixture.expect("fixture view");
        window.run_until_parked();
        window.update(|_, cx| {
            view.update(cx, |v, cx| {
                v.model.select(Some(1));
                cx.notify();
            })
        });
        window.run_until_parked();
        window.update(|_, cx| {
            view.update(cx, |v, cx| {
                assert!(v.model.page().is_none());
                let query = v.model.reveal().expect("fixture artifact");
                let ticket = v.begin(query, cx);
                v.finish(ticket, Some(Reply::Content("test prompt".into())), cx);
            })
        });
        window.run_until_parked();
        window.simulate_keystrokes("escape");
        assert!(back.get());
    }
}
