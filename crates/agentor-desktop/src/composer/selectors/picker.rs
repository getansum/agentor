use super::{Composer, Event, Props};
use crate::{
    theme::{ACCENT, MUTED, RAISED, row},
    ui::icon,
};
use agentor_desktop_model::{
    composer::{ModelOption, ModelSelection},
    default_model,
};
use gpui::{prelude::*, *};
use gpui_component::{
    Disableable, IconName, Sizable,
    button::{Button, ButtonVariants},
    input::{Input, InputEvent, InputState},
    popover::Popover,
};

pub(super) struct Picker {
    search: Entity<InputState>,
    models: Vec<ModelOption>,
    selected: ModelSelection,
    label: String,
    /// The model of new chats, below the choices for this one.
    default_model: Option<default_model::Props>,
    disabled: bool,
    open: bool,
    submenu: Option<usize>,
    cursor: usize,
    scroll: ScrollHandle,
}
impl EventEmitter<ModelSelection> for Picker {}
impl EventEmitter<default_model::Change> for Picker {}

impl Picker {
    pub(super) fn create(
        props: &Props,
        w: &mut Window,
        cx: &mut Context<Composer>,
    ) -> Entity<Self> {
        let view = cx.new(|cx: &mut Context<Self>| {
            let search = cx.new(|cx| InputState::new(w, cx).placeholder("Search models…"));
            cx.subscribe(&search, |this, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    this.cursor = 0;
                    this.submenu = None;
                    this.scroll.set_offset(Default::default());
                    cx.notify();
                }
            })
            .detach();
            Self {
                search,
                models: vec![],
                selected: ModelSelection {
                    model: None,
                    effort: None,
                },
                label: props.model_label(),
                default_model: None,
                disabled: true,
                open: false,
                submenu: None,
                cursor: 0,
                scroll: ScrollHandle::new(),
            }
        });
        cx.subscribe(&view, |this, _, value: &ModelSelection, cx| {
            let p = &this.vm.props;
            if p.enabled && !p.fixed_configuration && p.current.is_some() {
                cx.emit(Event::Model(value.clone()));
            }
        })
        .detach();
        cx.subscribe(&view, |this, _, change: &default_model::Change, cx| {
            let p = &this.vm.props;
            if p.enabled && !p.fixed_configuration && p.current.is_some() {
                cx.emit(Event::DefaultModel(change.clone()));
            }
        })
        .detach();
        view
    }
    pub(super) fn sync(&mut self, p: &Props, cx: &mut Context<Self>) {
        self.disabled = !p.enabled || p.current.is_none() || p.fixed_configuration;
        if self.disabled || self.models != p.models {
            self.open = false;
            self.submenu = None;
        }
        self.models.clone_from(&p.models);
        self.selected = ModelSelection {
            model: p.model.clone(),
            effort: p.effort,
        };
        self.label = p.model_label();
        self.default_model.clone_from(&p.default_model);
        cx.notify();
    }
    fn choose(&mut self, item: &Choice, cx: &mut Context<Self>) {
        match item {
            Choice::More(i) => {
                self.submenu = Some(*i);
                self.cursor = 0;
                self.scroll.set_offset(Default::default());
            }
            Choice::Apply(value) => {
                self.open = false;
                cx.emit(value.clone());
            }
        }
        cx.notify();
    }
    /// What new chats use and how to change it. It never changes this chat.
    fn default_footer(&self, cx: &mut Context<Self>) -> Option<Div> {
        let props = self.default_model.as_ref()?;
        let (status, actions) = (props.status(), props.actions());
        if status.is_none() && actions.is_empty() {
            return None;
        }
        let mut footer = div()
            .debug_selector(|| "default-model-menu".into())
            .mt_1()
            .pt_1()
            .border_t_1()
            .border_color(rgb(RAISED))
            .text_size(px(12.));
        if let Some(status) = status {
            footer = footer.child(div().px_2().min_w_0().text_color(rgb(MUTED)).child(status));
        }
        for (index, (label, change)) in actions.into_iter().enumerate() {
            footer = footer.child(
                div()
                    .debug_selector(move || format!("default-model-action-{index}"))
                    .child(
                        Button::new(("default-model-action", index))
                            .xsmall()
                            .w_full()
                            .ghost()
                            .justify_start()
                            .child(div().min_w_0().truncate().child(label))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.open = false;
                                cx.emit(change.clone());
                                cx.notify();
                            })),
                    ),
            );
        }
        Some(footer)
    }
    fn menu(&mut self, cx: &mut Context<Self>) -> Div {
        let items = choices(&self.models, self.submenu, &self.search.read(cx).value());
        let mut menu = div()
            .w(px(304.))
            .text_size(px(13.))
            .child(Input::new(&self.search).small());
        if let Some(i) = self.submenu {
            menu = menu.child(
                row(30.)
                    .id("back")
                    .cursor_pointer()
                    .text_color(rgb(ACCENT))
                    .child(icon(IconName::ChevronLeft))
                    .child(div().truncate().child(self.models[i].key.clone()))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.submenu = None;
                        this.cursor = 0;
                        cx.notify();
                    })),
            );
        }
        let mut list = div()
            .id("choices")
            .max_h(px(278.))
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .mt_1();
        if items.is_empty() {
            list = list.child(row(32.).text_color(rgb(MUTED)).child("No models found"));
        }
        for (i, (label, choice)) in items.iter().cloned().enumerate() {
            let selected = match &choice {
                Choice::More(j) => self.selected.model.as_ref() == Some(&self.models[*j].key),
                Choice::Apply(value) => value == &self.selected,
            };
            list = list.child(
                row(28.)
                    .id(("option", i))
                    .px_2()
                    .rounded_md()
                    .cursor_pointer()
                    .when(self.cursor == i, |s| s.bg(rgb(RAISED)))
                    .hover(|s| s.bg(rgb(RAISED)))
                    .when(selected, |s| s.text_color(rgb(ACCENT)))
                    .child(div().min_w_0().flex_1().truncate().child(label))
                    .when(selected, |s| s.child(icon(IconName::Check)))
                    .when(matches!(choice, Choice::More(_)), |s| {
                        s.child(icon(IconName::ChevronRight))
                    })
                    .on_click(cx.listener(move |this, _, _, cx| this.choose(&choice, cx))),
            );
        }
        let footer = self
            .submenu
            .is_none()
            .then(|| self.default_footer(cx))
            .flatten();
        menu.child(list)
            .children(footer)
            .capture_key_down(cx.listener(move |this, e: &KeyDownEvent, _, cx| {
                match e.keystroke.key.as_str() {
                    "up" => this.cursor = this.cursor.saturating_sub(1),
                    "down" => this.cursor = (this.cursor + 1).min(items.len().saturating_sub(1)),
                    "enter" => {
                        if let Some((_, choice)) = items.get(this.cursor) {
                            this.choose(choice, cx)
                        }
                    }
                    "escape" if this.submenu.is_some() => {
                        this.submenu = None;
                        this.cursor = 0;
                    }
                    _ => return,
                }
                this.scroll.scroll_to_item(this.cursor);
                cx.stop_propagation();
                cx.notify();
            }))
    }
}
#[derive(Clone)]
enum Choice {
    More(usize),
    Apply(ModelSelection),
}
fn choices(models: &[ModelOption], submenu: Option<usize>, query: &str) -> Vec<(String, Choice)> {
    if let Some(m) = submenu.and_then(|i| models.get(i)) {
        return m
            .effort_options()
            .map(|(name, effort)| {
                (
                    name,
                    Choice::Apply(ModelSelection {
                        model: Some(m.key.clone()),
                        effort,
                    }),
                )
            })
            .collect();
    }
    let query = query.trim().to_lowercase();
    let mut rows = vec![];
    if "default model".contains(&query) {
        rows.push((
            "Default model".into(),
            Choice::Apply(ModelSelection {
                model: None,
                effort: None,
            }),
        ));
    }
    let mut seen = std::collections::HashSet::new();
    for (i, m) in models.iter().enumerate() {
        if seen.insert(&m.key) && m.key.to_lowercase().contains(&query) {
            rows.push((
                m.key.clone(),
                if m.efforts.is_empty() {
                    Choice::Apply(ModelSelection {
                        model: Some(m.key.clone()),
                        effort: None,
                    })
                } else {
                    Choice::More(i)
                },
            ));
        }
    }
    rows
}
impl Render for Picker {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let view = cx.entity();
        Popover::new("model-picker")
            .anchor(Corner::BottomLeft)
            .open(self.open)
            .track_focus(&self.search.focus_handle(cx))
            .on_open_change(cx.listener(|this, open, w, cx| {
                this.open = *open && !this.disabled;
                this.submenu = None;
                this.cursor = 0;
                this.search.update(cx, |s, cx| s.set_value("", w, cx));
                cx.notify();
            }))
            .trigger(
                Button::new("choose-model")
                    .debug_selector(|| "choose-model".into())
                    .xsmall()
                    .w_full()
                    .disabled(self.disabled)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .child(self.label.clone()),
                    )
                    .child(icon(IconName::ChevronDown)),
            )
            .content(move |_, _, cx| view.update(cx, |this, cx| this.menu(cx)))
    }
}
