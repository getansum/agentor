//! Settings emits intentions only; the coordinator supplies confirmed values.
use crate::{theme::*, ui::control};
use agentor_desktop_model::{
    composer::Picker,
    settings::{Event, Props},
};
use gpui::{prelude::*, *};
use gpui_component::{Disableable, IconName, Selectable, button::Button};

actions!(desktop, [ShowSettings, CloseSettings]);

pub fn init(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("ctrl-,", ShowSettings, None),
        #[cfg(target_os = "macos")]
        KeyBinding::new("cmd-,", ShowSettings, None),
        KeyBinding::new("escape", CloseSettings, Some("DesktopSettings")),
    ]);
}

pub struct Settings {
    props: Props,
    focus: FocusHandle,
}
impl EventEmitter<Event> for Settings {}
impl Settings {
    pub fn new(props: Props, cx: &mut Context<Self>) -> Self {
        Self {
            props,
            focus: cx.focus_handle(),
        }
    }
    pub fn focus(&self, w: &mut Window) {
        w.focus(&self.focus);
    }
    pub fn sync(&mut self, props: Props, cx: &mut Context<Self>) {
        if self.props != props {
            self.props = props;
            cx.notify();
        }
    }
    pub fn example(cx: &mut Context<Self>) -> Self {
        Self::new(
            Props {
                project: "Example".into(),
                sidebar: true,
                notifications: true,
                current: Some(1),
                busy: true,
                mode: "Ask".into(),
                models: vec!["Local".into()],
                profiles: vec!["Reviewer".into()],
                ..Default::default()
            },
            cx,
        )
    }
    fn toggle(&self, label: &'static str, enabled: bool, event: Event, cx: &Context<Self>) -> Div {
        row(40.).child(label).child(div().flex_1()).child(
            Button::new(label)
                .label(if enabled { "On" } else { "Off" })
                .selected(enabled)
                .disabled(self.props.current.is_none())
                .on_click(cx.listener(move |_, _, _, cx| cx.emit(event.clone()))),
        )
    }
    fn choices(&self, name: &'static str, picker: Picker, cx: &Context<Self>) -> Div {
        let (active, choices) = self.props.choices(picker);
        let session = self.props.current;
        div()
            .py_2()
            .child(div().mb_2().child(name))
            .child(
                div().flex().flex_wrap().gap_2().children(
                    std::iter::once(None)
                        .chain(choices.iter().map(|s| Some(s.as_str())))
                        .enumerate()
                        .map(|(i, choice)| {
                            let value = choice.map(str::to_owned);
                            Button::new((name, i))
                                .label(choice.unwrap_or("Default").to_owned())
                                .selected(active == choice)
                                .disabled(!self.props.editable())
                                .on_click(cx.listener(move |_, _, _, cx| {
                                    if let Some(id) = session {
                                        cx.emit(Event::Choose(id, picker, value.clone()));
                                    }
                                }))
                        }),
                ),
            )
            .when_some(
                active.filter(|s| !choices.iter().any(|c| c == s)),
                |s, current| s.child(format!("Current: {current}")),
            )
    }
}
impl Render for Settings {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = &self.props;
        let activity = row(40.)
            .child("Activity panel")
            .child(div().flex_1())
            .children(
                [("Auto", None), ("Show", Some(true)), ("Hide", Some(false))]
                    .into_iter()
                    .map(|(label, value)| {
                        Button::new(label)
                            .label(label)
                            .selected(p.activity == value)
                            .disabled(p.current.is_none())
                            .on_click(
                                cx.listener(move |_, _, _, cx| cx.emit(Event::Activity(value))),
                            )
                    }),
            );
        let status = if p.pending {
            "Applying changes…"
        } else if p.busy {
            "The current response keeps its settings. Changes apply to new messages."
        } else {
            "Model and profile changes apply to new messages."
        };
        div()
            .id("desktop-settings")
            .track_focus(&self.focus)
            .key_context("DesktopSettings")
            .on_action(cx.listener(|_, _: &CloseSettings, _, cx| cx.emit(Event::Close)))
            .w(px(540.))
            .max_w_full()
            .max_h_full()
            .overflow_y_scroll()
            .p_4()
            .bg(rgb(CANVAS))
            .border_1()
            .border_color(rgb(RAISED))
            .rounded_lg()
            .font_family("IBM Plex Sans")
            .text_size(px(13.))
            .text_color(rgb(TEXT))
            .child(
                row(HEADER)
                    .child(heading().child("Settings"))
                    .child(div().flex_1())
                    .child(
                        control("Close settings", IconName::Close, false)
                            .on_click(cx.listener(|_, _, _, cx| cx.emit(Event::Close))),
                    ),
            )
            .child(
                div()
                    .mt_3()
                    .text_color(rgb(ACCENT))
                    .child(format!("Project · {}", p.project)),
            )
            .child(self.toggle(
                "Sessions sidebar",
                p.sidebar,
                Event::Sidebar(!p.sidebar),
                cx,
            ))
            .child(activity)
            .child(self.toggle(
                "Background notifications",
                p.notifications,
                Event::Notifications(!p.notifications),
                cx,
            ))
            .when_some(p.current, |s, id| {
                s.child(
                    div()
                        .mt_3()
                        .pt_3()
                        .border_t_1()
                        .border_color(rgb(RAISED))
                        .text_color(rgb(ACCENT))
                        .child(format!("Session #{id} · Access: {}", p.mode)),
                )
                .child(self.choices("Model", Picker::Model, cx))
                .child(self.choices("Agent profile", Picker::Profile, cx))
                .child(div().mt_2().text_color(rgb(DIM)).child(status))
            })
            .when_some(p.error.clone(), |s, error| {
                s.child(div().mt_2().text_color(rgb(AMBER)).child(error))
            })
    }
}
