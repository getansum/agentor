use super::{Composer, Event, Props, model::Mode};
mod picker;
use gpui::{prelude::*, *};
use gpui_component::{
    Sizable,
    select::{Select, SelectEvent, SelectItem, SelectState},
};
use picker::Picker;

pub(super) struct Selectors {
    mode: Entity<SelectState<Vec<String>>>,
    model: Entity<Picker>,
    profile: Entity<SelectState<Vec<String>>>,
}

fn combo<D: gpui_component::select::SelectDelegate + 'static>(
    items: D,
    searchable: bool,
    window: &mut Window,
    cx: &mut Context<Composer>,
    event: impl Fn(&<D::Item as SelectItem>::Value) -> Option<Event> + 'static,
) -> Entity<SelectState<D>> {
    let state = cx.new(|cx| SelectState::new(items, None, window, cx).searchable(searchable));
    cx.subscribe(&state, move |this, _, choice: &SelectEvent<D>, cx| {
        if !this.vm.props.fixed_configuration
            && this.vm.props.current.is_some()
            && let SelectEvent::Confirm(Some(value)) = choice
            && let Some(action) = event(value)
            && if matches!(action, Event::Mode(_)) {
                this.vm.props.mode_enabled
            } else {
                this.vm.props.enabled
            }
        {
            cx.emit(action);
        }
    })
    .detach();
    state
}

impl Selectors {
    pub(super) fn new(props: &Props, window: &mut Window, cx: &mut Context<Composer>) -> Self {
        let controls = Self {
            mode: combo(Vec::new(), false, window, cx, |label: &String| {
                Mode::ALL
                    .into_iter()
                    .find(|m| m.label() == label)
                    .map(Event::Mode)
            }),
            model: Picker::create(props, window, cx),
            profile: combo(Vec::new(), false, window, cx, |label: &String| {
                Some(Event::Profile(
                    (label != "Default profile").then(|| label.clone()),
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
            || old.effort != new.effort
            || old.default_model != new.default_model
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
        self.model.update(cx, |s, cx| s.sync(p, cx));
        self.profile.update(cx, |s, cx| {
            let default = "Default profile";
            let mut values = vec![default.to_owned()];
            values.extend(p.profiles.iter().cloned());
            let selected = p.profile.as_deref().unwrap_or(default).to_owned();
            if !values.contains(&selected) {
                values.push(selected.clone());
            }
            s.set_items(values, w, cx);
            s.set_selected_value(&selected, w, cx);
        });
    }

    pub(super) fn controls(&self, p: &Props) -> [Stateful<Div>; 3] {
        let disabled = !p.enabled || p.current.is_none();
        [
            field(
                "mode",
                128.,
                Select::new(&self.mode)
                    .placeholder("Mode")
                    .menu_width(px(174.))
                    .disabled(!p.mode_enabled || p.current.is_none()),
            ),
            div()
                .id("model")
                .debug_selector(|| "model".into())
                .flex_1()
                .min_w_0()
                .max_w(px(240.))
                .child(self.model.clone()),
            field(
                "profile",
                176.,
                Select::new(&self.profile)
                    .placeholder("Profile")
                    .menu_width(px(210.))
                    .disabled(disabled),
            ),
        ]
    }
}

fn field<D: gpui_component::select::SelectDelegate + 'static>(
    id: &'static str,
    width: f32,
    select: Select<D>,
) -> Stateful<Div> {
    div()
        .id(id)
        .debug_selector(|| id.into())
        .flex_1()
        .min_w_0()
        .max_w(px(width))
        .child(select.xsmall().w_full())
}
