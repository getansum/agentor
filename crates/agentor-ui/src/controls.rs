use crate::theme::{CONTROL, FOCUS, RAISED};
use gpui::{Styled, px, rgb};
use gpui_component::{
    Disableable, Icon, IconName, Selectable, Sizable,
    button::{Button, ButtonVariants},
};

pub fn icon(name: IconName) -> Icon {
    Icon::new(name).size(px(15.))
}

pub fn control(id: &'static str, name: IconName, selected: bool) -> Button {
    Button::new(id)
        .ghost()
        .xsmall()
        .size(px(CONTROL))
        .icon(icon(name))
        .tooltip(id)
        .selected(selected)
}

pub fn send(busy: bool, enabled: bool) -> Button {
    let name = if busy {
        IconName::Close
    } else {
        IconName::ArrowUp
    };
    control(if busy { "Stop" } else { "Send" }, name, false)
        .disabled(!enabled)
        .bg(rgb(if enabled { FOCUS } else { RAISED }))
}
