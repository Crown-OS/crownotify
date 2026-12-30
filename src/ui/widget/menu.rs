//! The panel a card's surplus actions open into.
//!
//! A sender can attach more actions than the card is wide. The ones that fit
//! get a pill; the rest go here, because dropping them silently is how an app's
//! "Snooze" stops existing.

use crownui::{
    ext::Kind,
    prelude::{CursorIcon, Element, Listeners, Role, Semantic, Styled, hstack, text, vstack},
};

use crate::{
    model::Action,
    ui::{
        action::CardAction,
        activation::Activation,
        widget::{button::FOCUS_RING, tap::tap},
    },
};

const ROW_HEIGHT: f32 = 30.0;
const ROW_PAD_X: f32 = 12.0;
const PAD_Y: f32 = 4.0;
const RADIUS: f32 = 10.0;
const ROW_RADIUS: f32 = 6.0;

/// Every action in `items`, one row each; a click invokes it through
/// `activation`.
pub fn menu(activation: Activation, items: Vec<Action>) -> Element<impl Kind> {
    let theme = activation.env.theme;
    let rows: Vec<_> = items
        .into_iter()
        .map(|Action { key, label, .. }| {
            hstack((theme.text.body.apply(text(label.clone()).truncate()),))
                .h(ROW_HEIGHT)
                .px(ROW_PAD_X)
                .items_center()
                .rounded(ROW_RADIUS)
                .cursor(CursorIcon::Pointer)
                .hover(move |variant| variant.bg(theme.palette.separator))
                .focus_visible(move |variant| {
                    variant
                        .border(FOCUS_RING)
                        .border_color(theme.palette.accent)
                })
                .role(Role::Button)
                .label(label)
                .on_click(tap(move |cx| {
                    activation.perform(cx, CardAction::Invoke(key.clone()))
                }))
        })
        .collect();
    vstack(rows)
        .py(PAD_Y)
        .rounded(RADIUS)
        .bg(theme.palette.field)
}
