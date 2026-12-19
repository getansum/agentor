use super::{Composer, Event, Props, model::Mode};
use gpui::{prelude::*, *};
use gpui_component::{
    Sizable,
    select::{Select, SelectEvent, SelectState},
};

type Combo = Entity<SelectState<Vec<String>>>;

pub(super) struct Selectors {
    mode: Combo,
    model: Combo,
    profile: Combo,
}

fn combo(
    window: &mut Window,
    cx: &mut Context<Composer>,
    allow_busy: bool,
    event: impl Fn(&str) -> Option<Event> + 'static,
) -> Combo {
    let state = cx.new(|cx| SelectState::new(Vec::<String>::new(), None, window, cx));
    cx.subscribe(
        &state,
        move |this, _, choice: &SelectEvent<Vec<String>>, cx| {
            if this.vm.props.enabled
                && (allow_busy || !this.vm.props.busy)
                && let SelectEvent::Confirm(Some(value)) = choice
                && let Some(action) = event(value)
            {
                cx.emit(action);
            }
        },
    )
    .detach();
    state
}

impl Selectors {
    pub(super) fn new(props: &Props, window: &mut Window, cx: &mut Context<Composer>) -> Self {
        let controls = Self {
            mode: combo(window, cx, true, |label| {
                Mode::ALL
                    .into_iter()
                    .find(|m| m.label() == label)
                    .map(Event::Mode)
            }),
            model: combo(window, cx, false, |label| {
                Some(Event::Model(
                    (label != "Default model").then(|| label.to_owned()),
                ))
            }),
            profile: combo(window, cx, false, |label| {
                Some(Event::Profile(
                    (label != "Default profile").then(|| label.to_owned()),
                ))
            }),
        };
        controls.update(props, window, cx);
        controls
    }
    pub(super) fn sync(
        &mut self,
        old: &Props,
        new: &Props,
        window: &mut Window,
        cx: &mut Context<Composer>,
    ) {
        if old.current != new.current {
            *self = Self::new(new, window, cx);
        } else if old.ack != new.ack
            || old.mode != new.mode
            || old.model != new.model
            || old.profile != new.profile
            || old.models != new.models
            || old.profiles != new.profiles
            || old.enabled != new.enabled
        {
            self.update(new, window, cx);
        }
    }
    fn update(&self, p: &Props, w: &mut Window, cx: &mut Context<Composer>) {
        let mode = match p.mode.as_str() {
            "ReadOnly" => Some(Mode::ReadOnly),
            "ReadWrite" => Some(Mode::ReadWrite),
            "Bypass" => Some(Mode::Bypass),
            _ => None,
        };
        self.mode.update(cx, |s, cx| {
            s.set_items(Mode::ALL.map(|m| m.label().to_owned()).to_vec(), w, cx);
            if let Some(mode) = mode {
                s.set_selected_value(&mode.label().to_owned(), w, cx);
            } else {
                s.set_selected_index(None, w, cx);
            }
        });
        for (select, default, items, value) in [
            (&self.model, "Default model", &p.models, &p.model),
            (&self.profile, "Default profile", &p.profiles, &p.profile),
        ] {
            let mut values = vec![default.to_string()];
            values.extend(items.iter().cloned());
            let selected = value.as_deref().unwrap_or(default).to_owned();
            if !values.contains(&selected) {
                values.push(selected.clone());
            }
            select.update(cx, |s, cx| {
                s.set_items(values, w, cx);
                s.set_selected_value(&selected, w, cx);
            });
        }
    }
    pub(super) fn controls(&self, p: &Props) -> [impl IntoElement; 3] {
        [
            ("mode", &self.mode, "Mode", 128., 174.),
            ("model", &self.model, "Model", 240., 290.),
            ("profile", &self.profile, "Profile", 176., 210.),
        ]
        .map(|(id, state, label, max, menu)| {
            div()
                .id(id)
                .debug_selector(|| id.into())
                .flex_1()
                .min_w_0()
                .max_w(px(max))
                .child(
                    Select::new(state)
                        .placeholder(label)
                        .xsmall()
                        .w_full()
                        .menu_width(px(menu))
                        .disabled(!p.enabled || (p.busy && id != "mode") || p.current.is_none()),
                )
        })
    }
}
