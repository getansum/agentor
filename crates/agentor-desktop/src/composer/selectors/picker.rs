use super::{Composer, Event, Props};
use crate::{
    theme::{ACCENT, MUTED, RAISED, row},
    ui::icon,
};
use agentor_desktop_model::composer::{ModelOption, ModelSelection};
use gpui::{prelude::*, *};
use gpui_component::{
    Disableable, IconName, Sizable,
    button::Button,
    input::{Input, InputEvent, InputState},
    popover::Popover,
};

pub(super) struct Picker {
    search: Entity<InputState>,
    models: Vec<ModelOption>,
    selected: ModelSelection,
    label: String,
    disabled: bool,
    open: bool,
    submenu: Option<usize>,
    cursor: usize,
    scroll: ScrollHandle,
}
impl EventEmitter<ModelSelection> for Picker {}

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
        menu.child(list)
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
