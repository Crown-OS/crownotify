//! What a control tells assistive technology about the state it is in.

use crownui::{
    ext::{Kind, NodeId},
    prelude::{Cx, Element, Runtime, View},
};

pub struct StatefulKind<V, B> {
    content: V,
    bind_state: B,
}

impl<V, B> Kind for StatefulKind<V, B>
where
    V: View,
    B: FnOnce(&mut Cx, NodeId) + 'static,
{
    const NAME: &'static str = "stateful";

    fn mount(self, cx: &mut Cx, node: NodeId) {
        let content = cx.build(self.content);
        cx.adopt_children(node, vec![content]);
        (self.bind_state)(cx, content);
    }
}

/// A switch that is on while `is_on` says so.
pub fn checked<V: View>(
    content: V,
    is_on: impl FnMut(&mut Runtime) -> bool + 'static,
) -> Element<impl Kind> {
    Element::new(StatefulKind {
        content,
        bind_state: move |cx: &mut Cx, node| cx.bind_checked(node, is_on),
    })
}

/// A button whose panel is open while `is_open` says so.
pub fn expandable<V: View>(
    content: V,
    is_open: impl FnMut(&mut Runtime) -> bool + 'static,
) -> Element<impl Kind> {
    Element::new(StatefulKind {
        content,
        bind_state: move |cx: &mut Cx, node| cx.bind_expanded(node, is_open),
    })
}
